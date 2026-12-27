//! On-demand video overlay: while wanted, phone H.264 goes through a platform transcoder (decode,
//! composite, encode) and the encoder output to the car. Switches happen only at phone IDRs,
//! which a video focus toggle forces.
//! SPDX-License-Identifier: GPL-2.0-only
//! Keyframe toggle ported from aa-proxy-rs (src/display.rs) by Mariusz Białończyk and contributors.

use crate::frame::{Header, FIRST, LAST};
use crate::h264;
use crate::patch;
use crate::protos::ControlMessageType::MESSAGE_SERVICE_DISCOVERY_RESPONSE;
use crate::protos::MediaMessageId::*;
use crate::protos::VideoFocusMode::*;
use crate::protos::*;
use log::{info, warn};
use protobuf::Message;
use std::collections::VecDeque;
use std::mem::{replace, take};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::sync::futures::Notified;
use tokio::sync::Notify;

/// Output flags.
pub const KEY: i32 = 1;
pub const PARAMS: i32 = 2;
pub const FAILED: i32 = 4;
/// DATA message header: id and AA timestamp. Outputs reserve it in front of the AU.
pub const HDR: usize = 10;

const DATA: u16 = MEDIA_MESSAGE_DATA as u16;
const CFG: u16 = MEDIA_MESSAGE_CODEC_CONFIG as u16;
const SETUP: u16 = MEDIA_MESSAGE_SETUP as u16;
const START: u16 = MEDIA_MESSAGE_START as u16;
const STOP: u16 = MEDIA_MESSAGE_STOP as u16;
const ACK: u16 = MEDIA_MESSAGE_ACK as u16;
const FOCUS: u16 = MEDIA_MESSAGE_VIDEO_FOCUS_NOTIFICATION as u16;
const FOCUS_REQUEST: u16 = MEDIA_MESSAGE_VIDEO_FOCUS_REQUEST as u16;
const SDR: u16 = MESSAGE_SERVICE_DISCOVERY_RESPONSE as u16;

/// Wait for the IDR of a switch; the toggle repeats after it.
const DEADLINE: Duration = Duration::from_secs(3);
const COOLDOWN: Duration = Duration::from_secs(1);
const WINDOW: Duration = Duration::from_secs(4);
pub const MAX_AU: usize = 8 << 20;
/// An AU in the transcoder longer than this means it stalled.
const STALL: Duration = Duration::from_secs(1);
/// Minimal input pts step; outputs between steps are redraws.
const STEP: i64 = 1000;
const RATES: (i32, i32) = (2_000_000, 40_000_000);

static WANT: AtomicBool = AtomicBool::new(false);
static GEN: AtomicI32 = AtomicI32::new(1);
static INBOX: Mutex<Weak<Inbox>> = Mutex::new(Weak::new());

/// Hardware transcoder. Outputs arrive through `output`, tagged with the `gen` given to `start`.
pub trait Codec {
    /// `cfg`: phone Annex-B SPS+PPS; `view`: visible (x, y, w, h) in video pixels.
    /// Asynchronous: later failures arrive as a FAILED output.
    fn start(
        &mut self,
        gen: i32,
        cfg: &[u8],
        size: (i32, i32),
        fps: i32,
        bitrate: i32,
        view: [i32; 4],
    ) -> bool;
    /// `au` is valid only during the call; `key`: a phone IDR. False on failure.
    fn input(&mut self, au: &[u8], pts_us: i64, key: bool) -> bool;
    /// Idempotent.
    fn stop(&mut self);
    /// The car's video geometry became known or changed.
    fn screen(&mut self, _size: (i32, i32), _view: [i32; 4], _dpi: i32) {}
    /// Updates the virtual mouse pointer drawn over the video stream.
    fn cursor(&mut self, _visible: bool, _x: f32, _y: f32, _pressed: bool) {}
}

#[derive(Default)]
struct Inbox {
    q: Mutex<VecDeque<Out>>,
    wake: Notify,
}

struct Out {
    gen: i32,
    data: Vec<u8>,
    pts: i64,
    flags: i32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sets whether the overlay is wanted (persists across sessions) and wakes the session.
pub fn want(on: bool) {
    WANT.store(on, Relaxed);
    if let Some(i) = lock(&INBOX).upgrade() {
        i.wake.notify_one();
    }
}

/// Queues one encoder output for the session; any thread. `data`: HDR reserved bytes, then the output.
pub fn output(gen: i32, data: Vec<u8>, pts: i64, flags: i32) {
    let flags = if data.len() < HDR {
        flags | FAILED
    } else {
        flags
    };
    if let Some(i) = lock(&INBOX).upgrade() {
        lock(&i.q).push_back(Out {
            gen,
            data,
            pts,
            flags,
        });
        i.wake.notify_one();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Pass,
    /// Waiting for the IDR to switch in at.
    Starting,
    Active,
    /// Waiting for the IDR to switch back at.
    Stopping,
    /// Transcoder failed; waiting for the IDR to switch back at.
    Recover,
}

/// Session-scoped switch between pass-through and transcoding of the phone's main video.
/// Every phone video media message gets exactly one ack: the HU's for it or its 1:1 replacement, else a synthesized one.
pub(crate) struct Overlay {
    codec: Option<Box<dyn Codec>>,
    inbox: Arc<Inbox>,
    state: State,
    /// Deadline of the current switch: the toggle repeats, or Starting gives up.
    until: Instant,
    retried: bool,
    /// Set by a failed switch; cleared when the overlay is unwanted.
    latched: bool,
    pub video: Option<u8>,
    /// Per video config: (fps, width margin, height margin).
    configs: Vec<(i32, i32, i32, i32)>,
    h264: bool,
    index: usize,
    session: i32,
    focus: VideoFocusMode,
    /// Latest phone SPS+PPS, its frame size and level_idc.
    cfg: Vec<u8>,
    size: (i32, i32),
    level: u8,
    /// Last geometry passed to `Codec::screen`.
    screen: ((i32, i32), [i32; 4], i32),
    /// Encoder SPS+PPS, patched for zero latency.
    enc: Vec<u8>,
    /// Active transcoder generation; 0 if none.
    gen: i32,
    t0: Instant,
    pts: i64,
    /// AA timestamp of the last matched output.
    ts: [u8; 8],
    /// (pts, AA timestamp) of AUs handed to the transcoder.
    fifo: VecDeque<(i64, [u8; 8])>,
    /// FIFO front pts and the poll that first saw it.
    seen: (i64, Instant),
    /// Phone CODEC_CONFIG awaiting its 1:1 replacement.
    held: Option<Vec<u8>>,
    /// Phone params to prepend to the next AU for the decoder.
    pre: Vec<u8>,
    /// HU acks to drop, one per unmatched output.
    swallow: u32,
    /// Synthesized acks not yet sent.
    acks: u32,
    /// Phone video media messages of the current media session not acked to the phone yet.
    owed: u32,
    /// Current phone video message, if collected rather than forwarded.
    asm: Option<Vec<u8>>,
    /// Current DATA message has an IDR.
    idr: bool,
    /// A forwarded phone video message is partially relayed.
    busy: bool,
    /// A toggle waits for the cooldown.
    due: bool,
    toggled: Option<Instant>,
    /// Pass bitrate window start and DATA bytes since.
    window: Instant,
    bytes: usize,
    bitrate: i32,
    measured: bool,
    /// Whole messages queued to the car and to the phone.
    car: Vec<Vec<u8>>,
    phone: Vec<Vec<u8>>,
    /// Keep the screen from the phone while the car shows its own (`set_keep_screen`).
    keep: bool,
    /// Keep the transcoder active from media start without dynamic focus-toggle switching (mouse pointer mode).
    always: bool,
    /// Backoff deadline before retrying transcoding after a latched failure in `always` mode.
    retry_at: Option<Instant>,
    /// The phone's video media session runs (START..STOP).
    started: bool,
    /// The car shows its own screen and the phone does not know: phone video is dropped and acked here.
    blind: bool,
    /// The car gave the screen back: blind until a key frame, asked for by a toggle at the next poll and again every
    /// DEADLINE; when the phone is asked next and whether it was asked again.
    back: Option<(Ask, bool)>,
    /// The phone asked the car for its own screen (e.g. Android Auto's exit to the car's screen): the car's answer is
    /// the phone's to see.
    asked: bool,
    /// The rest of a dropped phone video message.
    skip: bool,
    /// The message collected is a phone CODEC_CONFIG sent while blind: it is not delivered, but its SPS+PPS are what
    /// the phone's next key frames refer to.
    hide: bool,
    /// The phone IDR that ends blindness is collected, to put the phone's SPS+PPS in front if it has none: the car's
    /// decoder may still hold the transcoder's, or have been reset by its own screen.
    resume: bool,
}

/// When the phone is next asked for a key frame for the car's screen.
#[derive(Clone, Copy, Debug)]
enum Ask {
    /// At the next poll.
    Now,
    /// A [`DEADLINE`] after the next poll.
    Later,
    At(Instant),
}

fn projected(f: VideoFocusMode) -> bool {
    matches!(
        f,
        VIDEO_FOCUS_PROJECTED | VIDEO_FOCUS_PROJECTED_NO_INPUT_FOCUS
    )
}

/// Resolution/fps-scaled initial bitrate before `State::Pass` has measured one (8 Mbps at 1080p30).
fn default_bitrate((w, h): (i32, i32), fps: i32) -> i32 {
    let pixels_per_s = i64::from(w.max(1)) * i64::from(h.max(1)) * i64::from(fps.max(1));
    let scaled = 8_000_000_i64 * pixels_per_s / (1920 * 1080 * 30);
    scaled.clamp(i64::from(RATES.0), i64::from(RATES.1)) as i32
}

fn has_sps(au: &[u8]) -> bool {
    h264::nals(au).any(|n| h264::nal_type(n) == h264::NAL_SPS)
}

fn encode(id: u16, m: &impl Message) -> Vec<u8> {
    let mut v = id.to_be_bytes().to_vec();
    // Cannot fail: required fields are always set.
    let _ = m.write_to_vec(&mut v);
    v
}

impl Overlay {
    pub fn new(codec: Option<Box<dyn Codec>>) -> Self {
        let inbox = Arc::<Inbox>::default();
        // Only a session that can transcode gets woken.
        if codec.is_some() {
            *lock(&INBOX) = Arc::downgrade(&inbox);
        }
        let now = Instant::now();
        Self {
            codec,
            inbox,
            state: State::Pass,
            until: now,
            retried: false,
            latched: false,
            video: None,
            configs: Vec::new(),
            h264: false,
            index: 0,
            session: 0,
            focus: VIDEO_FOCUS_PROJECTED,
            cfg: Vec::new(),
            size: (0, 0),
            level: 0,
            screen: Default::default(),
            enc: Vec::new(),
            gen: 0,
            t0: now,
            pts: 0,
            ts: [0; 8],
            fifo: VecDeque::new(),
            seen: (0, now),
            held: None,
            pre: Vec::new(),
            swallow: 0,
            acks: 0,
            owed: 0,
            asm: None,
            idr: false,
            busy: false,
            due: false,
            toggled: None,
            window: now,
            bytes: 0,
            bitrate: 8_000_000,
            measured: false,
            car: Vec::new(),
            phone: Vec::new(),
            keep: false,
            always: false,
            retry_at: None,
            started: false,
            blind: false,
            back: None,
            asked: false,
            skip: false,
            hide: false,
            resume: false,
        }
    }

    /// When the car shows its own screen (reverse camera, its menus), the phone is not told: Android Auto keeps its
    /// displays on, so a full-screen app (Fermata) plays on as it does behind another Android Auto app; the phone's video
    /// is dropped and acked in the car's name. When the car gives the screen back, a toggle gets a key frame for it.
    pub fn set_keep_screen(&mut self, on: bool) {
        self.keep = on;
    }

    /// The phone restarted: its video starts over; the codec and the settings stay.
    pub fn restart(&mut self) {
        self.halt();
        let (keep, always) = (self.keep, self.always);
        *self = Self::new(self.codec.take());
        self.keep = keep;
        self.always = always;
    }

    /// Keeps the transcoder active from `MEDIA_MESSAGE_START` without dynamic focus-toggle switching
    /// on cursor show/hide (continuous transcoding for touchpad mouse pointer mode).
    pub fn set_always(&mut self, on: bool) {
        self.always = on;
    }

    /// Updates the virtual mouse pointer on the platform compositor.
    pub fn set_cursor(&mut self, visible: bool, x: f32, y: f32, pressed: bool) {
        if let Some(c) = self.codec.as_mut() {
            c.cursor(visible, x, y, pressed);
        }
    }

    /// Current parsed video frame size and visible viewport, once SPS/PPS has been seen.
    pub fn geometry(&self) -> Option<((i32, i32), [i32; 4])> {
        let (size, view, _) = self.screen;
        (size.0 > 0 && size.1 > 0).then_some((size, view))
    }

    /// Completes when outputs or a want change are pending.
    pub fn woken(&self) -> Notified<'_> {
        self.inbox.wake.notified()
    }

    /// One phone->car frame; true to relay it as is.
    pub fn phone(&mut self, h: Header, plain: &[u8]) -> crate::Result<bool> {
        if self.video != Some(h.ch) {
            return Ok(true);
        }
        let last = h.flags & LAST != 0;
        if self.skip {
            self.skip = !last;
            return Ok(false);
        }
        if h.flags & FIRST != 0 {
            if self.asm.is_some() {
                return Err(format!(
                    "channel {}: new message before the previous one ended",
                    h.ch
                )
                .into());
            }
            let id = plain.first_chunk().map(|b| u16::from_be_bytes(*b));
            if matches!(id, Some(DATA | CFG)) {
                self.owed += 1;
            }
            if self.blind && matches!(id, Some(DATA | CFG)) {
                let key = id == Some(CFG) || h264::has_idr(plain.get(HDR..).unwrap_or_default());
                if self.back.is_some() && key {
                    info!("overlay: key frame for the car's screen, passing through again");
                    self.blind = false;
                    self.back = None;
                    // A toggle still due would take the screen from the phone once more.
                    self.due = false;
                    self.resume = id == Some(DATA);
                } else if id == Some(CFG) {
                    // A config the encoder starts or changes with: the key frame that ends blindness may come without it.
                    self.acks += 1;
                    self.hide = true;
                    self.asm = Some(Vec::with_capacity((h.total as usize).min(MAX_AU)));
                } else {
                    self.acks += 1;
                    self.skip = !last;
                    return Ok(false);
                }
            }
        }
        if self.hide {
            let Some(msg) = &mut self.asm else {
                self.hide = false;
                return Ok(false);
            };
            msg.extend_from_slice(plain);
            if msg.len() > MAX_AU {
                return Err(format!("channel {}: message exceeds {MAX_AU} bytes", h.ch).into());
            }
            if let Some(msg) = self.asm.take_if(|_| last) {
                self.hide = false;
                self.cache(msg.get(2..).unwrap_or_default());
            }
            return Ok(false);
        }
        if h.flags & FIRST != 0 {
            let id = plain.first_chunk().map(|b| u16::from_be_bytes(*b));
            let collect = match id {
                // Pass gets the phone cfg from CODEC_CONFIG only.
                Some(DATA) if self.state == State::Pass && !self.resume => {
                    self.bytes += plain.len().max(h.total as usize);
                    false
                }
                Some(DATA) => {
                    let au = plain.get(HDR..).unwrap_or_default();
                    self.idr = h264::has_idr(au);
                    if self.idr {
                        self.cache(au);
                    }
                    self.idr || self.state != State::Starting
                }
                Some(CFG) => true,
                Some(id) => {
                    if last {
                        self.control(id, &plain[2..]);
                    }
                    false
                }
                None => false,
            };
            self.asm = collect.then(|| Vec::with_capacity((h.total as usize).min(MAX_AU)));
        }
        let Some(msg) = &mut self.asm else {
            self.busy = !last;
            return Ok(true);
        };
        msg.extend_from_slice(plain);
        if msg.len() > MAX_AU {
            return Err(format!("channel {}: message exceeds {MAX_AU} bytes", h.ch).into());
        }
        if let Some(msg) = self.asm.take_if(|_| last) {
            self.message(msg);
        }
        Ok(false)
    }

    /// One complete car->phone message; false to drop it.
    pub fn car(&mut self, ch: u8, msg: &mut Vec<u8>) -> bool {
        let Some(id) = msg.first_chunk().map(|b| u16::from_be_bytes(*b)) else {
            return true;
        };
        match id {
            SDR if ch == 0 => {
                let Ok(sdr) = ServiceDiscoveryResponse::parse_from_bytes(&msg[2..]) else {
                    return true;
                };
                if let Some(s) = sdr
                    .services
                    .iter()
                    .find(|s| patch::main_video(&s.media_sink_service))
                {
                    self.video = u8::try_from(s.id()).ok();
                    self.configs = s
                        .media_sink_service
                        .video_configs
                        .iter()
                        .map(|c| {
                            // frame_rate() maps an omitted or unknown value to the proto2 default, VIDEO_FPS_60
                            let fps = match c.frame_rate() {
                                VideoFrameRateType::VIDEO_FPS_60 => 60,
                                VideoFrameRateType::VIDEO_FPS_30 => 30,
                            };
                            let (wm, hm) = (c.width_margin() as i32, c.height_margin() as i32);
                            (fps, wm, hm, c.density() as i32)
                        })
                        .collect();
                    info!("overlay: video channel {:?}", self.video);
                }
            }
            FOCUS if self.video == Some(ch) => {
                if let Ok(n) = VideoFocusNotification::parse_from_bytes(&msg[2..]) {
                    let f = n.focus();
                    if take(&mut self.asked) && !projected(f) {
                        if self.blind {
                            info!("overlay: the phone asked for the car's screen itself");
                            self.blind = false;
                            self.back = None;
                            self.due = false;
                        }
                        self.focus = f;
                        return true;
                    }
                    if self.blind {
                        if !projected(f) {
                            // Took it again before the key frame came: a late one is dropped too, and no toggle is due.
                            self.back = None;
                            self.due = false;
                        } else if !self.started {
                            // No video to recover: the phone's next media session starts with a config and a key frame.
                            info!(
                                "overlay: the car gave the screen back, no phone video meanwhile"
                            );
                            self.blind = false;
                            self.back = None;
                            self.due = false;
                            self.focus = f;
                        } else {
                            self.focus = f;
                            if self.back.is_none() {
                                info!("overlay: the car gave the screen back, asking the phone for a key frame");
                                self.back = Some((Ask::Now, false));
                                self.inbox.wake.notify_one();
                            }
                        }
                        return false;
                    }
                    // Only H.264 key frames are recognised to resume at.
                    if self.keep && self.started && self.h264 && !projected(f) {
                        self.go_blind();
                        return false;
                    }
                    self.focus = f;
                }
            }
            ACK if self.video == Some(ch) => {
                if let Ok(mut a) = Ack::parse_from_bytes(&msg[2..]) {
                    let n = a.ack.unwrap_or(1);
                    let k = n.min(self.swallow);
                    self.swallow -= k;
                    // A late ack of a stopped media session is not for what the current one is owed
                    if a.session_id() == self.session {
                        self.owed = self.owed.saturating_sub(n - k);
                    }
                    if k == 0 {
                        return true;
                    }
                    if n == k {
                        // An ack of 0 stays as is.
                        return n == 0;
                    }
                    a.set_ack(n - k);
                    a.receive_timestamp_ns.truncate((n - k) as usize);
                    *msg = encode(ACK, &a);
                }
            }
            _ => {}
        }
        true
    }

    /// Processes outputs, want changes and deadlines.
    pub fn poll(&mut self, now: Instant) {
        let outs = take(&mut *lock(&self.inbox.q));
        outs.into_iter().for_each(|o| self.output(o, now));
        if let Some(&(pts, _)) = self.fifo.front() {
            if self.seen.0 != pts {
                self.seen = (pts, now);
            } else if now.saturating_duration_since(self.seen.1) > STALL {
                warn!("overlay: transcoder stalled");
                self.recover(now);
            }
        }
        match self.back {
            // Between STOP and START (a toggle restarts the media session) there is nothing to ask a key frame of.
            _ if !self.started => {}
            Some((Ask::Now, retried)) => {
                self.back = Some((Ask::At(now + DEADLINE), retried));
                self.toggle(now);
            }
            Some((Ask::Later, retried)) => self.back = Some((Ask::At(now + DEADLINE), retried)),
            // Never P-frames without their reference: asked again until a key frame, forced or the phone's own, comes.
            Some((Ask::At(until), retried)) if now >= until => {
                if !retried {
                    warn!("overlay: no key frame yet after the car gave the screen back, asking again");
                }
                self.back = Some((Ask::At(now + DEADLINE), true));
                self.toggle(now);
            }
            _ => {}
        }
        let want = self.want_active();
        if !want {
            self.latched = false;
            self.retry_at = None;
        } else if self.latched && self.always && self.retry_at.is_some_and(|t| now >= t) {
            self.latched = false;
            self.retry_at = None;
        }
        match self.state {
            State::Pass if self.wanted() => {
                info!("overlay: switching in");
                self.toggle(now);
                self.starting(now);
            }
            State::Pass => {
                let e = now.saturating_duration_since(self.window);
                if e >= WINDOW {
                    if self.bytes > 0 {
                        // bits/s x 5/4
                        let rate = self.bytes as f64 * 10.0 / e.as_secs_f64();
                        self.bitrate = (rate as i32).clamp(RATES.0, RATES.1);
                        self.measured = true;
                    }
                    self.window = now;
                    self.bytes = 0;
                }
            }
            State::Starting if !want => self.abort(false),
            State::Active if !want => {
                info!("overlay: switching out");
                self.toggle(now);
                self.state = State::Stopping;
                self.until = now + DEADLINE;
            }
            State::Stopping if want => {
                info!("overlay: staying in");
                self.acks += u32::from(self.held.take().is_some());
                self.state = State::Active;
            }
            State::Starting | State::Stopping | State::Recover if now >= self.until => {
                self.until = now + DEADLINE;
                if self.state == State::Starting && replace(&mut self.retried, true) {
                    warn!("overlay: no IDR from the phone");
                    self.abort(true);
                } else {
                    self.toggle(now);
                }
            }
            _ => {}
        }
        self.kick(now);
    }

    /// Hands out queued messages; car-bound ones only between forwarded messages.
    pub fn flush(
        &mut self,
        car: impl FnMut(&[u8]) -> crate::Result<()>,
        phone: impl FnMut(&[u8]) -> crate::Result<()>,
    ) -> crate::Result<()> {
        if self.acks > 0 {
            let n = take(&mut self.acks);
            self.owed = self.owed.saturating_sub(n);
            self.phone.push(self.ack(n));
        }
        self.phone.iter().map(Vec::as_slice).try_for_each(phone)?;
        self.phone.clear();
        if !self.busy {
            self.car.iter().map(Vec::as_slice).try_for_each(car)?;
            self.car.clear();
        }
        Ok(())
    }

    fn ack(&self, n: u32) -> Vec<u8> {
        let mut a = Ack::new();
        a.set_session_id(self.session);
        a.set_ack(n);
        encode(ACK, &a)
    }

    /// One phone frame after the car is gone, dropped by the caller: its video media messages are owed an ack all the same.
    pub fn discard(&mut self, h: Header, plain: &[u8]) {
        if self.video != Some(h.ch) || h.flags & FIRST == 0 {
            return;
        }
        match plain.first_chunk().map(|b| u16::from_be_bytes(*b)) {
            Some(DATA | CFG) => self.owed += 1,
            Some(START) if h.flags & LAST != 0 => {
                if let Ok(s) = Start::parse_from_bytes(&plain[2..]) {
                    self.session = s.session_id();
                }
            }
            Some(STOP) => self.owed = 0,
            _ => {}
        }
    }

    /// After the car is gone: the ack of every phone video message still owed one, so that the phone, which waits for acks
    /// before it sends more, keeps its video going.
    pub fn settle(&mut self) -> Option<Vec<u8>> {
        // Pending synthesized acks are for messages counted in `owed`.
        self.acks = 0;
        let n = take(&mut self.owed);
        (n > 0 && self.video.is_some()).then(|| self.ack(n))
    }

    fn want_active(&self) -> bool {
        self.always || WANT.load(Relaxed)
    }

    fn wanted(&self) -> bool {
        self.want_active()
            && self.started
            && !self.latched
            && self.video.is_some()
            && self.h264
            && !self.cfg.is_empty()
            && projected(self.focus)
            && self.codec.is_some()
            && !self.blind
    }

    /// True when `always` mode can enter `State::Starting` directly at `MEDIA_MESSAGE_START`
    /// (before `CODEC_CONFIG` populates `self.cfg`, since `START` is immediately followed by `CODEC_CONFIG` + IDR).
    fn can_start_always(&self) -> bool {
        self.always
            && !self.latched
            && self.video.is_some()
            && self.h264
            && projected(self.focus)
            && self.codec.is_some()
            && !self.blind
    }

    /// The car took the screen: from now on the phone's video is dropped and acked here.
    fn go_blind(&mut self) {
        info!("overlay: the car took the screen, kept from the phone");
        if self.state != State::Pass {
            self.halt();
            self.acks += u32::from(self.held.take().is_some());
            self.pass();
        }
        // A message being collected goes nowhere: its rest is dropped (a config only cached), and it is acked here.
        if let Some(msg) = self.asm.take() {
            self.acks += 1;
            if msg.starts_with(&CFG.to_be_bytes()) {
                self.asm = Some(msg);
                self.hide = true;
            } else {
                self.skip = true;
            }
        }
        // A toggle still due would make the phone send a key frame for nothing.
        self.due = false;
        self.blind = true;
        self.back = None;
        self.resume = false;
        self.inbox.wake.notify_one();
    }

    fn starting(&mut self, now: Instant) {
        self.state = State::Starting;
        self.until = now + DEADLINE;
        self.retried = false;
    }

    fn pass(&mut self) {
        self.state = State::Pass;
        self.window = Instant::now();
        self.bytes = 0;
    }

    /// Phone SETUP/START/STOP and focus requests.
    fn control(&mut self, id: u16, body: &[u8]) {
        match id {
            FOCUS_REQUEST => {
                self.asked = VideoFocusRequestNotification::parse_from_bytes(body)
                    .is_ok_and(|r| !projected(r.mode()));
            }
            SETUP => {
                self.h264 = Setup::parse_from_bytes(body)
                    .is_ok_and(|s| s.type_() == MediaCodecType::MEDIA_CODEC_VIDEO_H264_BP)
            }
            START => {
                let Ok(s) = Start::parse_from_bytes(body) else {
                    return;
                };
                self.session = s.session_id();
                self.index = s.configuration_index() as usize;
                self.started = true;
                if self.always {
                    self.latched = false;
                    self.retry_at = None;
                }
                // A fresh media session sends a config and a key frame by itself: asked again only if they do not come.
                if let Some((_, retried)) = self.back {
                    self.back = Some((Ask::Later, retried));
                }
                // A fresh media session sends CODEC_CONFIG and an IDR by itself.
                if self.state == State::Pass && (self.wanted() || self.can_start_always()) {
                    info!("overlay: switching in at media start");
                    self.starting(Instant::now());
                }
            }
            // The media session is over: nothing in flight gets acked.
            STOP => {
                if self.state != State::Pass {
                    info!("overlay: media stopped");
                }
                self.fifo.clear();
                self.held = None;
                self.swallow = 0;
                self.started = false;
                // Nothing to ask a key frame of until the next START
                if self.blind {
                    self.due = false;
                }
                self.owed = 0;
                self.halt();
                self.pass();
            }
            _ => {}
        }
    }

    /// One complete collected phone message: CODEC_CONFIG or DATA.
    fn message(&mut self, msg: Vec<u8>) {
        if msg.starts_with(&CFG.to_be_bytes()) {
            self.cache(&msg[2..]);
            match self.state {
                State::Pass => self.car.push(msg),
                State::Active => {
                    self.pre = msg[2..].to_vec();
                    self.acks += 1;
                }
                State::Stopping => {
                    self.pre = msg[2..].to_vec();
                    self.hold(msg);
                }
                State::Starting | State::Recover => self.hold(msg),
            }
            return;
        }
        if take(&mut self.resume) && msg.len() >= HDR {
            let au = &msg[HDR..];
            self.car.push(if has_sps(au) || self.cfg.is_empty() {
                msg
            } else {
                [&msg[..HDR], &self.cfg, au].concat()
            });
            return;
        }
        match self.state {
            State::Pass => self.car.push(msg),
            // Malformed: no header.
            _ if msg.len() < HDR => self.acks += 1,
            State::Starting => self.switch_in(msg),
            State::Active => self.transcode(msg),
            State::Stopping if !self.idr => self.transcode(msg),
            State::Recover if !self.idr => self.acks += 1,
            State::Stopping | State::Recover => self.switch_back(msg),
        }
    }

    fn switch_in(&mut self, msg: Vec<u8>) {
        if self.cfg.is_empty() || self.size.0 <= 0 || self.size.1 <= 0 {
            warn!("overlay: no SPS/PPS cached at switch_in, passing through");
            self.abort(false);
            self.car.push(msg);
            return;
        }
        let gen = GEN.fetch_add(1, Relaxed);
        let (fps, view, _) = self.view();
        let (w, h) = self.size;
        let bitrate = if self.measured {
            self.bitrate
        } else {
            default_bitrate(self.size, fps)
        };
        // The decoder must not hold frames for reordering.
        let mut cfg = Vec::new();
        h264::zero_latency(&self.cfg, &mut cfg, u8::MAX);
        if !self
            .codec
            .as_mut()
            .is_some_and(|c| c.start(gen, &cfg, self.size, fps, bitrate, view))
        {
            warn!("overlay: transcoder start failed");
            self.abort(true);
            self.car.push(msg);
            return;
        }
        info!(
            "overlay: transcoding {w}x{h} {fps} fps {} kbit/s",
            bitrate / 1000
        );
        self.gen = gen;
        self.state = State::Active;
        if let Some(held) = &self.held {
            self.pre = held[2..].to_vec();
        }
        self.transcode(msg);
    }

    fn transcode(&mut self, msg: Vec<u8>) {
        self.pts = (self.t0.elapsed().as_micros() as i64).max(self.pts + STEP);
        self.fifo
            .push_back((self.pts, msg[2..HDR].try_into().unwrap_or_default()));
        let (au, key) = (&msg[HDR..], self.idr);
        let ok = match self.codec.as_mut() {
            Some(c) if self.pre.is_empty() && !key => c.input(au, self.pts, key),
            // Only cfg and IDR AUs carry an SPS to patch; P-frames are not scanned.
            Some(c) => {
                let mut buf = Vec::with_capacity(self.pre.len() + au.len() + 16);
                h264::zero_latency(&take(&mut self.pre), &mut buf, u8::MAX);
                if key {
                    h264::zero_latency(au, &mut buf, u8::MAX);
                } else {
                    buf.extend_from_slice(au);
                }
                c.input(&buf, self.pts, key)
            }
            None => false,
        };
        if !ok {
            warn!("overlay: transcoder input failed");
            self.recover(Instant::now());
        }
    }

    fn recover(&mut self, now: Instant) {
        self.halt();
        self.toggle(now);
        self.state = State::Recover;
        self.until = now + DEADLINE;
    }

    /// Stops the transcoder and synth-acks the AUs it holds; its outputs are dropped from now on.
    fn halt(&mut self) {
        if let Some(c) = self.codec.as_mut().filter(|_| self.gen != 0) {
            c.stop();
        }
        self.acks += self.fifo.len() as u32;
        self.fifo.clear();
        self.gen = 0;
        self.pre.clear();
    }

    /// Back to pass-through at the phone IDR `msg`.
    fn switch_back(&mut self, msg: Vec<u8>) {
        info!("overlay: passing through");
        self.halt();
        if self.state == State::Recover {
            self.latch();
        }
        self.car.extend(self.held.take());
        let au = &msg[HDR..];
        self.car.push(if has_sps(au) {
            msg
        } else {
            [&msg[..HDR], &self.cfg, au].concat()
        });
        self.pass();
    }

    /// Gives up switching in.
    fn abort(&mut self, latch: bool) {
        self.car.extend(self.held.take());
        if latch {
            self.latch();
        }
        self.pass();
    }

    fn latch(&mut self) {
        self.latched = true;
        if self.always {
            self.retry_at = Some(Instant::now() + DEADLINE);
        }
    }

    fn hold(&mut self, msg: Vec<u8>) {
        self.acks += u32::from(self.held.replace(msg).is_some());
    }

    /// Caches the SPS+PPS in `buf` if it has a parsable SPS.
    fn cache(&mut self, buf: &[u8]) {
        let p = h264::params(buf);
        let sps = h264::nals(&p)
            .find(|n| h264::nal_type(n) == h264::NAL_SPS)
            .and_then(|n| Some((h264::sps_size(n)?, *n.get(3)?)));
        if let Some(((w, h), level)) = sps {
            self.size = (w as i32, h as i32);
            self.level = level;
            self.cfg = p;
            let (_, view, dpi) = self.view();
            let screen = (self.size, view, dpi);
            if self.screen != screen {
                self.screen = screen;
                if let Some(c) = self.codec.as_mut() {
                    c.screen(self.size, view, dpi);
                }
            }
        }
    }

    /// FPS, visible (x, y, w, h) and density of the current video config.
    fn view(&self) -> (i32, [i32; 4], i32) {
        let (fps, wm, hm, dpi) = self
            .configs
            .get(self.index)
            .copied()
            .unwrap_or((30, 0, 0, 0));
        let (w, h) = self.size;
        (fps, [wm / 2, hm / 2, w - wm, h - hm], dpi)
    }

    fn output(&mut self, o: Out, now: Instant) {
        // gen 0 (none) never matches.
        if o.gen != self.gen {
            return;
        }
        if o.flags & FAILED != 0 {
            warn!("overlay: transcoder failed");
            return self.recover(now);
        }
        let au = &o.data[HDR..];
        if o.flags & PARAMS != 0 {
            self.enc.clear();
            h264::zero_latency(au, &mut self.enc, self.level);
            // In Stopping, held is the phone's switch-back cfg.
            if self.state == State::Active && self.held.take().is_some() {
                self.car.push([&CFG.to_be_bytes(), &self.enc[..]].concat());
            }
            return;
        }
        let late = self.fifo.iter().take_while(|f| f.0 < o.pts).count();
        self.fifo.drain(..late);
        self.acks += late as u32;
        match self.fifo.front() {
            Some(&(pts, ts)) if pts == o.pts => {
                self.fifo.pop_front();
                self.ts = ts;
            }
            // Dropping it would corrupt the HU decoder.
            _ => self.swallow += 1,
        }
        // Only key frames can carry an SPS; others are sent in place.
        let mut msg = if o.flags & KEY == 0 {
            o.data
        } else {
            let mut m = Vec::with_capacity(o.data.len() + self.enc.len());
            m.resize(HDR, 0);
            if !has_sps(au) {
                m.extend_from_slice(&self.enc);
            }
            h264::zero_latency(au, &mut m, self.level);
            m
        };
        msg[..2].copy_from_slice(&DATA.to_be_bytes());
        msg[2..HDR].copy_from_slice(&self.ts);
        self.car.push(msg);
    }

    fn toggle(&mut self, now: Instant) {
        self.due = true;
        self.kick(now);
    }

    /// Sends a due keyframe request once the cooldown allows.
    fn kick(&mut self, now: Instant) {
        if !self.due || self.toggled.is_some_and(|t| now < t + COOLDOWN) {
            return;
        }
        self.due = false;
        if !projected(self.focus) {
            warn!(
                "overlay: HU video focus {:?}, no keyframe request",
                self.focus
            );
            return;
        }
        self.toggled = Some(now);
        for f in [VIDEO_FOCUS_NATIVE, self.focus] {
            let mut n = VideoFocusNotification::new();
            n.set_focus(f);
            n.set_unsolicited(true);
            self.phone.push(encode(FOCUS, &n));
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.halt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{fragments, ENCRYPTED};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const CH: u8 = 3;
    const SESSION: i32 = 7;
    /// 1920x1080 baseline SPS without VUI.
    const SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5, 0x40,
    ];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    /// The overlay globals are process-wide.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[derive(Debug, PartialEq)]
    enum Call {
        Start(i32, Vec<u8>, (i32, i32), i32, i32, [i32; 4]),
        Input(Vec<u8>, i64, bool),
        Stop,
    }

    #[derive(Clone, Default)]
    struct Fake {
        calls: Rc<RefCell<Vec<Call>>>,
        fail: Rc<Cell<bool>>,
    }

    impl Codec for Fake {
        fn start(
            &mut self,
            gen: i32,
            cfg: &[u8],
            size: (i32, i32),
            fps: i32,
            bitrate: i32,
            view: [i32; 4],
        ) -> bool {
            let c = Call::Start(gen, cfg.to_vec(), size, fps, bitrate, view);
            self.calls.borrow_mut().push(c);
            !self.fail.get()
        }

        fn input(&mut self, au: &[u8], pts_us: i64, key: bool) -> bool {
            self.calls
                .borrow_mut()
                .push(Call::Input(au.to_vec(), pts_us, key));
            !self.fail.get()
        }

        fn stop(&mut self) {
            self.calls.borrow_mut().push(Call::Stop);
        }
    }

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&[0, 0, 0, 1], *n].concat())
            .collect()
    }

    fn params() -> Vec<u8> {
        annexb(&[SPS, PPS])
    }

    fn idr() -> Vec<u8> {
        annexb(&[&[0x65, 0x88, 0x84, 1]])
    }

    fn p(n: u8) -> Vec<u8> {
        annexb(&[&[0x41, 0x9a, n]])
    }

    fn data(ts: u64, au: &[u8]) -> Vec<u8> {
        [&DATA.to_be_bytes(), &ts.to_be_bytes()[..], au].concat()
    }

    fn cfg(au: &[u8]) -> Vec<u8> {
        [&CFG.to_be_bytes(), au].concat()
    }

    fn focus(f: VideoFocusMode) -> Vec<u8> {
        let mut n = VideoFocusNotification::new();
        n.set_focus(f);
        n.set_unsolicited(true);
        encode(FOCUS, &n)
    }

    fn ack(n: u32) -> Vec<u8> {
        let mut a = Ack::new();
        a.set_session_id(1);
        a.set_ack(n);
        a.receive_timestamp_ns = (0..n.into()).collect();
        encode(ACK, &a)
    }

    fn zl(au: &[u8], level: u8) -> Vec<u8> {
        let mut v = Vec::new();
        h264::zero_latency(au, &mut v, level);
        v
    }

    /// What the decoder gets for phone params followed by `au`.
    fn dec(au: &[u8]) -> Vec<u8> {
        zl(&[&params(), au].concat(), u8::MAX)
    }

    /// A session with a fake codec, a phone and a HU.
    struct T {
        ov: Overlay,
        calls: Rc<RefCell<Vec<Call>>>,
        fail: Rc<Cell<bool>>,
        now: Instant,
        /// Messages that reached the car, and the phone (acks excluded).
        car: Vec<Vec<u8>>,
        phone: Vec<Vec<u8>>,
        fwd: Vec<u8>,
        /// Phone media messages sent, acks the phone got, car messages the HU acked.
        sent: u32,
        acked: u32,
        hu: usize,
        _serial: MutexGuard<'static, ()>,
    }

    impl T {
        fn new(on: bool) -> Self {
            let serial = lock(&SERIAL);
            want(on);
            let fake = Fake::default();
            let mut t = T {
                calls: fake.calls.clone(),
                fail: fake.fail.clone(),
                ov: Overlay::new(Some(Box::new(fake))),
                now: Instant::now(),
                car: Vec::new(),
                phone: Vec::new(),
                fwd: Vec::new(),
                sent: 0,
                acked: 0,
                hu: 0,
                _serial: serial,
            };
            let mut sdr = ServiceDiscoveryResponse::new();
            let mut s = Service::new();
            s.set_id(CH.into());
            let sink = s.media_sink_service.mut_or_insert_default();
            sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
            let mut c = VideoConfiguration::new();
            c.set_frame_rate(VideoFrameRateType::VIDEO_FPS_60);
            c.set_width_margin(40);
            c.set_height_margin(20);
            sink.video_configs.push(c);
            sdr.services.push(s);
            assert!(t.ov.car(0, &mut encode(SDR, &sdr)));
            let mut setup = Setup::new();
            setup.set_type(MediaCodecType::MEDIA_CODEC_VIDEO_H264_BP);
            t.send(&encode(SETUP, &setup));
            t.start();
            t.car.clear();
            t
        }

        fn start(&mut self) {
            let mut s = Start::new();
            s.set_session_id(SESSION);
            s.set_configuration_index(0);
            self.send(&encode(START, &s));
        }

        /// Sends one phone message in frames.
        fn send(&mut self, msg: &[u8]) {
            self.sent += u32::from(matches!(msg[..2], [0, 0] | [0, 1]));
            for (kind, r) in fragments(msg.len()) {
                let part = &msg[r];
                let h = Header {
                    ch: CH,
                    flags: ENCRYPTED | kind,
                    total: if kind == FIRST { msg.len() as u32 } else { 0 },
                    hlen: 0,
                    len: part.len(),
                };
                if self.ov.phone(h, part).unwrap() {
                    self.fwd.extend_from_slice(part);
                    if kind & LAST != 0 {
                        self.car.push(take(&mut self.fwd));
                    }
                }
                self.flush();
            }
        }

        fn flush(&mut self) {
            let T {
                ov,
                car,
                phone,
                acked,
                ..
            } = self;
            ov.flush(
                |m| {
                    car.push(m.to_vec());
                    Ok(())
                },
                |m| {
                    if m.starts_with(&ACK.to_be_bytes()) {
                        let a = Ack::parse_from_bytes(&m[2..]).unwrap();
                        assert_eq!(a.session_id(), SESSION);
                        *acked += a.ack();
                    } else {
                        phone.push(m.to_vec());
                    }
                    Ok(())
                },
            )
            .unwrap();
        }

        fn poll(&mut self, secs: u64) {
            self.now += Duration::from_secs(secs);
            self.ov.poll(self.now);
            self.flush();
        }

        fn out(&mut self, gen: i32, au: &[u8], pts: i64, flags: i32) {
            output(gen, [&[0; HDR], au].concat(), pts, flags);
            self.poll(0);
        }

        fn focus(&mut self, f: VideoFocusMode) {
            let mut n = VideoFocusNotification::new();
            n.set_focus(f);
            assert!(self.ov.car(CH, &mut encode(FOCUS, &n)));
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.take()
        }

        /// Pts of the inputs since the last `calls`.
        fn inputs(&self) -> Vec<i64> {
            let calls = self.calls();
            calls
                .iter()
                .map(|c| match c {
                    Call::Input(_, pts, _) => *pts,
                    c => panic!("{c:?}"),
                })
                .collect()
        }

        /// The HU acks each media message it got, then the phone must have one ack per media message.
        fn settle(&mut self, lost: u32) {
            for m in &self.car[self.hu..] {
                if matches!(m[..2], [0, 0] | [0, 1]) {
                    let mut a = ack(1);
                    if self.ov.car(CH, &mut a) {
                        self.acked += Ack::parse_from_bytes(&a[2..]).unwrap().ack();
                    }
                }
            }
            self.hu = self.car.len();
            assert_eq!(self.acked + lost, self.sent);
        }

        /// Pass -> toggle -> Starting -> held cfg + IDR -> Active; returns the gen and IDR pts.
        fn active(&mut self) -> (i32, i64) {
            self.send(&cfg(&params()));
            self.poll(1);
            self.send(&cfg(&params()));
            self.send(&data(1, &idr()));
            match &self.calls()[..] {
                [Call::Start(gen, ..), Call::Input(au, pts, true)] => {
                    assert_eq!(*au, dec(&idr()));
                    (*gen, *pts)
                }
                c => panic!("{c:?}"),
            }
        }

        fn toggles(&self) -> usize {
            self.phone
                .iter()
                .filter(|m| **m == focus(VIDEO_FOCUS_NATIVE))
                .count()
        }
    }

    #[test]
    fn pass_is_byte_identical() {
        let mut t = T::new(false);
        let msgs = [
            cfg(&params()),
            data(5, &[params(), idr(), vec![7; 40_000]].concat()),
            data(6, &p(1)),
        ];
        msgs.iter().for_each(|m| t.send(m));
        t.poll(5);
        assert_eq!(t.car, msgs);
        assert!(t.phone.is_empty() && t.calls().is_empty());
        let other = Header {
            ch: CH + 1,
            flags: FIRST,
            total: 9,
            hlen: 0,
            len: 3,
        };
        assert!(t.ov.phone(other, &[0, 1, 2]).unwrap());
        t.settle(0);
    }

    impl T {
        /// The car's focus notification; true if it reached the phone.
        fn car_focus(&mut self, f: VideoFocusMode) -> bool {
            let mut n = VideoFocusNotification::new();
            n.set_focus(f);
            n.set_unsolicited(true);
            self.ov.car(CH, &mut encode(FOCUS, &n))
        }
    }

    #[test]
    fn keep_screen_hides_the_cars_own_screen() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&cfg(&params()));
        t.send(&data(1, &idr()));
        t.send(&data(2, &p(1)));
        let car = t.car.len();
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        t.flush();
        assert_eq!(t.acked, 0);
        t.send(&data(3, &[p(2), vec![5; 40_000]].concat()));
        t.send(&data(4, &p(3)));
        t.poll(5);
        assert_eq!(t.car.len(), car);
        assert!(t.phone.is_empty());
        assert_eq!(t.acked, 2);
        // What the car got before is acked by the car, late or not.
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE_TRANSIENT));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        assert_eq!(t.toggles(), 1);
        // Until the key frame the car gets nothing.
        t.send(&data(5, &p(4)));
        assert_eq!(t.car.len(), car);
        t.send(&data(6, &idr()));
        t.send(&data(7, &p(5)));
        assert_eq!(
            t.car[car..],
            [data(6, &[params(), idr()].concat()), data(7, &p(5))]
        );
        t.poll(10);
        assert_eq!(t.toggles(), 1);
        t.settle(0);
        // Back to normal: the car's next own screen is hidden again.
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
    }

    #[test]
    fn keep_screen_resumes_at_a_restarted_media_session() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&cfg(&params()));
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        t.send(&data(2, &p(1)));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        let car = t.car.len();
        // The toggle restarts the phone's media session: STOP and START pass, the session's cfg ends the blindness.
        t.send(&encode(STOP, &Stop::new()));
        t.start();
        t.send(&cfg(&params()));
        t.send(&data(3, &idr()));
        assert_eq!(t.car.len() - car, 4);
        assert_eq!(t.car[car + 2..], [cfg(&params()), data(3, &idr())]);
        t.settle(0);
    }

    #[test]
    fn keep_screen_asks_until_a_key_frame() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        t.poll(3);
        t.poll(3);
        assert_eq!(t.toggles(), 3);
        // No P-frames without their reference; the phone's own key frame ends it too.
        let car = t.car.len();
        t.send(&data(2, &p(1)));
        assert_eq!(t.car.len(), car);
        t.send(&data(3, &[params(), idr()].concat()));
        t.send(&data(4, &p(2)));
        assert_eq!(
            t.car[car..],
            [data(3, &[params(), idr()].concat()), data(4, &p(2))]
        );
        t.poll(10);
        assert_eq!(t.toggles(), 3);
        t.settle(0);
    }

    #[test]
    fn keep_screen_taken_again_before_the_key_frame() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        let car = t.car.len();
        t.send(&data(2, &idr()));
        t.poll(10);
        assert_eq!(t.car.len(), car);
        assert_eq!(t.toggles(), 1);
        t.settle(0);
    }

    #[test]
    fn keep_screen_off_or_before_media_tells_the_phone() {
        let mut t = T::new(false);
        assert!(t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(t.car_focus(VIDEO_FOCUS_PROJECTED));
        // The first one holds the serial lock.
        drop(t);
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&encode(STOP, &Stop::new()));
        assert!(t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(t.car_focus(VIDEO_FOCUS_PROJECTED));
    }

    #[test]
    fn keep_screen_ends_a_transcoding() {
        let mut t = T::new(true);
        t.ov.set_keep_screen(true);
        let (gen, i0) = t.active();
        t.send(&data(2, &p(1)));
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(t.calls().contains(&Call::Stop));
        t.flush();
        // Its late outputs are dropped; no switch in while the car shows its own screen.
        t.out(gen, &idr(), i0, KEY);
        t.poll(5);
        assert!(t.calls().is_empty());
        let car = t.car.len();
        t.send(&data(3, &p(2)));
        assert_eq!(t.car.len(), car);
        assert_eq!(t.toggles(), 1);
        t.settle(0);
    }

    #[test]
    fn keep_screen_resumes_with_the_phones_params() {
        let mut t = T::new(true);
        t.ov.set_keep_screen(true);
        let (gen, i0) = t.active();
        // The car's decoder was set up by the transcoder's params.
        let enc = annexb(&[SPS, &[0x68, 1]]);
        t.out(gen, &enc, 0, PARAMS);
        t.out(gen, &idr(), i0, KEY);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        let car = t.car.len();
        // A toggled key frame without an SPS gets the phone's in front.
        t.send(&data(5, &idr()));
        t.send(&data(6, &p(1)));
        assert_eq!(
            t.car[car..],
            [data(5, &[params(), idr()].concat()), data(6, &p(1))]
        );
        t.settle(0);
    }

    #[test]
    fn keep_screen_drops_a_message_being_collected() {
        let mut t = T::new(true);
        t.ov.set_keep_screen(true);
        t.active();
        let car = t.car.len();
        // The car takes the screen between the frames of a transcoded AU.
        let msg = data(2, &[p(1), vec![5; 40_000]].concat());
        t.sent += 1;
        let mut first = true;
        for (kind, r) in fragments(msg.len()) {
            let part = &msg[r];
            let h = Header {
                ch: CH,
                flags: ENCRYPTED | kind,
                total: if kind == FIRST { msg.len() as u32 } else { 0 },
                hlen: 0,
                len: part.len(),
            };
            assert!(!t.ov.phone(h, part).unwrap());
            if take(&mut first) {
                assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
            }
        }
        t.poll(1);
        assert_eq!(t.car.len(), car);
        t.send(&data(3, &p(2)));
        assert_eq!(t.car.len(), car);
        t.settle(0);
    }

    #[test]
    fn keep_screen_keeps_a_config_sent_meanwhile() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&cfg(&params()));
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        let car = t.car.len();
        // The phone's encoder restarts with other params while the car shows its own screen, the config in two frames.
        let new = annexb(&[SPS, &[0x68, 0xce, 0x38, 0x80]]);
        let msg = cfg(&new);
        t.sent += 1;
        for (flags, part) in [(FIRST, &msg[..5]), (LAST, &msg[5..])] {
            let h = Header {
                ch: CH,
                flags: ENCRYPTED | flags,
                total: if flags == FIRST { msg.len() as u32 } else { 0 },
                hlen: 0,
                len: part.len(),
            };
            assert!(!t.ov.phone(h, part).unwrap());
        }
        t.flush();
        assert_eq!(t.car.len(), car);
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        // A toggled key frame without an SPS gets the new params in front.
        t.send(&data(2, &idr()));
        assert_eq!(t.car[car..], [data(2, &[new, idr()].concat())]);
        t.settle(0);
    }

    #[test]
    fn keep_screen_drops_a_toggle_still_due() {
        // Taken again, and given back after the key frame: the toggle the cooldown held back is not sent later.
        for again in [true, false] {
            let mut t = T::new(false);
            t.ov.set_keep_screen(true);
            t.send(&data(1, &idr()));
            t.settle(0);
            assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
            assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
            t.poll(0);
            t.send(&data(2, &idr()));
            assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
            assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
            // Within the cooldown of the first toggle: held back
            t.poll(0);
            assert_eq!(t.toggles(), 1);
            if again {
                assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
            } else {
                t.send(&data(3, &idr()));
            }
            t.poll(1);
            t.poll(1);
            assert_eq!(t.toggles(), 1);
            t.settle(0);
        }
    }

    #[test]
    fn keep_screen_only_for_h264() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        let mut setup = Setup::new();
        setup.set_type(MediaCodecType::MEDIA_CODEC_VIDEO_H265);
        t.send(&encode(SETUP, &setup));
        t.start();
        assert!(t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(t.car_focus(VIDEO_FOCUS_PROJECTED));
    }

    #[test]
    fn keep_screen_without_media_asks_nothing() {
        // The media session stops and none starts before the car gives the screen back: nothing to recover.
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        t.send(&encode(STOP, &Stop::new()));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        t.poll(10);
        assert_eq!(t.toggles(), 0);
        // The next session passes from its start; the car's next own screen is hidden again.
        let car = t.car.len();
        t.start();
        t.send(&cfg(&params()));
        t.send(&data(2, &idr()));
        assert_eq!(t.car[car + 1..], [cfg(&params()), data(2, &idr())]);
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
    }

    #[test]
    fn keep_screen_waits_for_the_restarted_session() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        // The toggle stops the media session; no toggles until the next one starts
        t.send(&encode(STOP, &Stop::new()));
        t.poll(5);
        assert_eq!(t.toggles(), 1);
        // A fresh session gets its time to send a key frame by itself
        t.start();
        t.poll(1);
        assert_eq!(t.toggles(), 1);
        t.poll(3);
        assert_eq!(t.toggles(), 2);
        let car = t.car.len();
        t.send(&cfg(&params()));
        t.send(&data(2, &idr()));
        assert_eq!(t.car[car..], [cfg(&params()), data(2, &idr())]);
        t.settle(0);
    }

    #[test]
    fn keep_screen_lets_the_phone_leave_itself() {
        // Not hidden: the car's answer to the phone's own request for the car's screen, before or while hidden.
        for blind in [false, true] {
            let mut t = T::new(false);
            t.ov.set_keep_screen(true);
            t.send(&data(1, &idr()));
            t.settle(0);
            if blind {
                assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
                assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
            }
            let mut r = VideoFocusRequestNotification::new();
            r.set_mode(VIDEO_FOCUS_NATIVE);
            r.set_reason(VideoFocusReason::LAUNCH_NATIVE);
            t.send(&encode(FOCUS_REQUEST, &r));
            assert!(t.car_focus(VIDEO_FOCUS_NATIVE));
            t.poll(10);
            assert_eq!(t.toggles(), 0);
            assert!(t.car_focus(VIDEO_FOCUS_PROJECTED));
            let car = t.car.len();
            t.send(&data(2, &idr()));
            assert_eq!(t.car[car..], [data(2, &idr())]);
            t.settle(0);
            // The car's own screen later is hidden again.
            assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        }
    }

    #[test]
    fn keep_screen_caches_a_config_being_collected() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&cfg(&params()));
        t.send(&data(1, &idr()));
        t.settle(0);
        let car = t.car.len();
        // The car takes the screen between the frames of a new config.
        let new = annexb(&[SPS, &[0x68, 0xce, 0x38, 0x80]]);
        let msg = cfg(&new);
        t.sent += 1;
        for (flags, part) in [(FIRST, &msg[..5]), (LAST, &msg[5..])] {
            let h = Header {
                ch: CH,
                flags: ENCRYPTED | flags,
                total: if flags == FIRST { msg.len() as u32 } else { 0 },
                hlen: 0,
                len: part.len(),
            };
            assert!(!t.ov.phone(h, part).unwrap());
            if flags == FIRST {
                assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
            }
        }
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        t.send(&data(2, &idr()));
        assert_eq!(t.car[car..], [data(2, &[new, idr()].concat())]);
        t.settle(0);
    }

    #[test]
    fn keep_screen_drops_a_toggle_due_at_stop() {
        let mut t = T::new(false);
        t.ov.set_keep_screen(true);
        t.send(&data(1, &idr()));
        t.settle(0);
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        t.poll(0);
        t.send(&data(2, &idr()));
        assert!(!t.car_focus(VIDEO_FOCUS_NATIVE));
        assert!(!t.car_focus(VIDEO_FOCUS_PROJECTED));
        // Held back by the cooldown, then the media session stops
        t.poll(0);
        t.send(&encode(STOP, &Stop::new()));
        t.poll(2);
        assert_eq!(t.toggles(), 1);
        t.settle(0);
    }

    #[test]
    fn toggle_respects_focus() {
        let mut t = T::new(true);
        t.focus(VIDEO_FOCUS_NATIVE);
        t.send(&cfg(&params()));
        t.poll(1);
        assert!(t.phone.is_empty());
        t.focus(VIDEO_FOCUS_PROJECTED_NO_INPUT_FOCUS);
        t.poll(1);
        assert_eq!(
            t.phone,
            [
                focus(VIDEO_FOCUS_NATIVE),
                focus(VIDEO_FOCUS_PROJECTED_NO_INPUT_FOCUS)
            ]
        );
    }

    #[test]
    fn switch_in_maps_outputs_one_to_one() {
        let mut t = T::new(true);
        // 2.5 MB in 5 s: 4 Mbit/s, x5/4.
        t.send(&data(0, &[p(0), vec![1; 2_500_000]].concat()));
        t.poll(5);
        t.send(&cfg(&params()));
        t.poll(1);
        assert_eq!(t.toggles(), 1);
        t.send(&data(1, &p(1)));
        t.send(&cfg(&params()));
        t.send(&data(2, &idr()));
        let car = t.car.len();
        let (gen, rate, i0) = match &t.calls()[..] {
            [Call::Start(gen, c, size, fps, rate, view), Call::Input(au, pts, true)] => {
                assert_eq!(
                    (c, *size, *fps, *view),
                    (
                        &zl(&params(), u8::MAX),
                        (1920, 1080),
                        60,
                        [20, 10, 1880, 1060]
                    )
                );
                assert_eq!(*au, dec(&idr()));
                (*gen, *rate, *pts)
            }
            c => panic!("{c:?}"),
        };
        assert!((4_990_000..=5_000_100).contains(&rate), "{rate}");
        t.send(&data(3, &p(2)));
        t.send(&data(4, &p(3)));
        let [i1, i2] = t.inputs()[..] else { panic!() };
        assert!(i0 < i1 && i1 < i2);
        assert_eq!(t.car.len(), car);

        // Encoder level 0x33 above the phone's 0x28.
        let enc = annexb(&[&[&SPS[..3], &[0x33], &SPS[4..]].concat(), &[0x68, 1]]);
        t.out(gen, &enc, 0, PARAMS);
        assert_eq!(t.car[car][2 + 4 + 3], 0x28);
        t.out(gen, &idr(), i0, KEY);
        t.out(gen, &p(9), i1, 0);
        t.out(gen, &p(8), i2, 0);
        let enc = zl(&enc, 0x28);
        assert_eq!(
            t.car[car..],
            [
                cfg(&enc),
                data(2, &[enc, idr()].concat()),
                data(3, &p(9)),
                data(4, &p(8)),
            ]
        );
        t.settle(0);
    }

    /// What the phone is owed once the car is gone: its video messages less the acks it got.
    #[test]
    fn settle_acks_what_the_car_did_not() {
        let mut ov = Overlay::new(None);
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(CH.into());
        let sink = s.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        sink.video_configs.push(VideoConfiguration::new());
        sdr.services.push(s);
        assert!(ov.car(0, &mut encode(SDR, &sdr)));
        let h = |flags| Header {
            ch: CH,
            flags,
            total: 0,
            hlen: 0,
            len: 0,
        };
        let owed = |ov: &mut Overlay| {
            ov.settle().map(|m| {
                assert!(m.starts_with(&ACK.to_be_bytes()));
                let a = Ack::parse_from_bytes(&m[2..]).unwrap();
                (a.session_id(), a.ack())
            })
        };
        let mut s = Start::new();
        s.set_session_id(SESSION);
        s.set_configuration_index(0);
        assert!(ov.phone(h(FIRST | LAST), &encode(START, &s)).unwrap());
        let mut data = DATA.to_be_bytes().to_vec();
        data.extend_from_slice(&[0; 8]);
        data.extend_from_slice(b"au");
        for _ in 0..3 {
            assert!(ov.phone(h(FIRST | LAST), &data).unwrap());
        }
        // A config in two frames is one message
        let cfg = [&CFG.to_be_bytes()[..], SPS, PPS].concat();
        // (collected for the car, not relayed frame by frame)
        assert!(!ov.phone(h(FIRST), &cfg[..4]).unwrap());
        assert!(!ov.phone(h(LAST), &cfg[4..]).unwrap());
        let mut a = Ack::new();
        a.set_session_id(SESSION);
        a.set_ack(1);
        assert!(ov.car(CH, &mut encode(ACK, &a)));
        assert_eq!(owed(&mut ov), Some((SESSION, 3)));
        assert_eq!(owed(&mut ov), None);
        // Dropped after the car is gone: owed all the same
        ov.discard(h(FIRST), &data[..4]);
        ov.discard(h(LAST), &data[4..]);
        assert_eq!(owed(&mut ov), Some((SESSION, 1)));
        // A stopped media session has nothing in flight
        ov.discard(h(FIRST | LAST), &data);
        ov.discard(h(FIRST | LAST), &STOP.to_be_bytes());
        assert_eq!(owed(&mut ov), None);
    }

    #[test]
    fn dropped_and_unmatched_outputs_keep_acks() {
        let mut t = T::new(true);
        let (gen, i0) = t.active();
        t.out(gen, &params(), 0, PARAMS);
        (2..5).for_each(|i| t.send(&data(i, &p(i as u8))));
        let [_, _, i3] = t.inputs()[..] else { panic!() };
        let car = t.car.len();
        // The transcoder dropped the three AUs before i3.
        t.out(gen, &p(9), i3, 0);
        assert_eq!(t.car[car..], [data(4, &p(9))]);
        assert_eq!(t.acked, 3);
        // Unmatched: sent with the last timestamp; its HU ack is swallowed.
        t.out(gen, &p(8), i0, 0);
        assert_eq!(t.car[car + 1..], [data(4, &p(8))]);
        t.settle(0);
        // A multi-count ack loses only the swallowed part.
        t.out(gen, &p(7), i0, 0);
        let mut a = ack(3);
        assert!(t.ov.car(CH, &mut a));
        assert_eq!(a, ack(2));
        let mut a = ack(1);
        assert!(t.ov.car(CH, &mut a));
        assert_eq!(a, ack(1));
    }

    #[test]
    fn switch_out_sends_cfg_then_idr_then_passes() {
        let mut t = T::new(true);
        let (gen, _) = t.active();
        want(false);
        t.poll(1);
        assert_eq!(t.toggles(), 2);
        t.send(&data(2, &p(2)));
        assert_eq!(t.inputs().len(), 1);
        t.send(&cfg(&params()));
        let car = t.car.len();
        // The held switch-back cfg survives encoder params.
        t.out(gen, &params(), 0, PARAMS);
        t.send(&data(3, &idr()));
        assert_eq!(t.calls(), [Call::Stop]);
        t.send(&data(4, &p(4)));
        assert_eq!(
            t.car[car..],
            [
                cfg(&params()),
                data(3, &[params(), idr()].concat()),
                data(4, &p(4))
            ]
        );
        assert!(t.calls().is_empty());
        t.settle(0);
    }

    #[test]
    fn want_flapping_between_stopping_and_active() {
        let mut t = T::new(true);
        t.active();
        want(false);
        t.poll(1);
        t.send(&cfg(&params()));
        want(true);
        t.poll(0);
        t.send(&data(2, &p(2)));
        assert_eq!(t.calls(), [Call::Input(dec(&p(2)), t.ov.pts, false)]);
        want(false);
        t.poll(1);
        assert_eq!(t.toggles(), 3);
        let car = t.car.len();
        let key = data(3, &[params(), idr()].concat());
        t.send(&key);
        assert_eq!(t.calls(), [Call::Stop]);
        assert_eq!(t.car[car..], [key]);
        t.settle(0);
    }

    #[test]
    fn recover_after_failure_latches() {
        let mut t = T::new(true);
        let (gen, _) = t.active();
        t.send(&data(2, &p(2)));
        t.calls();
        t.out(gen, &[], 0, FAILED);
        assert_eq!(t.calls(), [Call::Stop]);
        t.poll(1);
        assert_eq!(t.toggles(), 2);
        let car = t.car.len();
        t.send(&data(3, &p(3)));
        t.send(&cfg(&params()));
        t.send(&data(4, &idr()));
        assert_eq!(
            t.car[car..],
            [cfg(&params()), data(4, &[params(), idr()].concat())]
        );
        // Stale outputs are dropped.
        t.out(gen, &p(9), 0, 0);
        assert_eq!(t.car.len(), car + 2);
        t.settle(0);
        t.poll(5);
        assert_eq!(t.toggles(), 2);
        want(false);
        t.poll(0);
        want(true);
        t.poll(0);
        assert_eq!(t.toggles(), 3);
        assert!(t.calls().is_empty());
    }

    #[test]
    fn recover_after_stall_and_input_failure() {
        let mut t = T::new(true);
        let (gen, _) = t.active();
        t.send(&data(2, &p(0)));
        t.poll(0);
        t.poll(1);
        assert_eq!(t.calls().len(), 1);
        t.poll(1);
        assert_eq!(t.calls(), [Call::Stop]);
        t.send(&data(99, &p(0)));
        t.send(&data(100, &idr()));
        assert!(t.calls().is_empty());
        t.out(gen, &p(9), 0, 0);
        t.settle(0);

        want(false);
        t.poll(1);
        want(true);
        t.poll(1);
        t.send(&cfg(&params()));
        t.send(&data(101, &idr()));
        t.calls();
        t.fail.set(true);
        t.send(&data(102, &p(0)));
        assert!(matches!(t.calls()[..], [Call::Input(..), Call::Stop]));
        t.send(&data(103, &idr()));
        t.settle(0);
    }

    #[test]
    fn redraws_between_inputs_keep_acks() {
        let mut t = T::new(true);
        let (gen, i0) = t.active();
        t.out(gen, &params(), 0, PARAMS);
        t.send(&data(2, &p(2)));
        t.send(&data(3, &p(3)));
        let [i1, i2] = t.inputs()[..] else { panic!() };
        assert!(i1 - i0 >= STEP && i2 - i1 >= STEP);
        t.out(gen, &idr(), i0, KEY);
        // Bitmap redraws on the last output take no AU still in flight.
        t.out(gen, &p(8), i0 + 1, 0);
        t.out(gen, &p(7), i0 + 2, 0);
        t.out(gen, &p(9), i1, 0);
        t.out(gen, &p(6), i2, 0);
        assert_eq!(t.acked, 0);
        assert_eq!(
            t.car[t.car.len() - 4..],
            [
                data(1, &p(8)),
                data(1, &p(7)),
                data(2, &p(9)),
                data(3, &p(6))
            ]
        );
        t.settle(0);
    }

    #[test]
    fn malformed_phone_messages() {
        let mut t = T::new(true);
        t.active();
        let car = t.car.len();
        // Short DATA is consumed, not forwarded.
        t.send(&[0, 0, 1]);
        assert_eq!((t.car.len(), t.acked), (car, 1));
        let h = |flags| Header {
            ch: CH,
            flags,
            total: 20,
            hlen: 0,
            len: HDR,
        };
        assert!(!t.ov.phone(h(FIRST), &data(5, &[])).unwrap());
        let err = t.ov.phone(h(FIRST), &data(6, &[])).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("channel {CH}: new message before the previous one ended")
        );
    }

    #[test]
    fn oversized_phone_message_fails() {
        let mut t = T::new(false);
        let h = |flags| Header {
            ch: CH,
            flags,
            total: u32::MAX,
            hlen: 0,
            len: 0,
        };
        assert!(!t.ov.phone(h(FIRST), &cfg(&[])).unwrap());
        let err = t.ov.phone(h(0), &vec![0; MAX_AU]).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("channel {CH}: message exceeds {MAX_AU} bytes")
        );
    }

    /// The transcoder's thread queues outputs while the session polls, and goes on while the session ends.
    #[test]
    fn outputs_from_another_thread() {
        const N: u32 = 500;
        let mut t = T::new(true);
        let (gen, i0) = t.active();
        (0..N).for_each(|i| t.send(&data(u64::from(i) + 2, &p(2))));
        let pts = t.inputs();
        let au = |i: u32| annexb(&[&[&[0x41][..], &i.to_be_bytes()].concat()]);
        let out = |au: &[u8], pts, flags| output(gen, [&[0; HDR], au].concat(), pts, flags);
        let car = t.car.len();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                out(&params(), 0, PARAMS);
                out(&idr(), i0, KEY);
                for (i, &pts) in (0..).zip(&pts) {
                    out(&au(i), pts, 0);
                    std::thread::yield_now();
                }
            });
            while t.car.len() < car + 2 + N as usize {
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), t.ov.woken()).await
                })
                .expect("outputs lost");
                t.poll(0);
            }
        });
        assert!((0..N)
            .map(|i| data(u64::from(i) + 2, &au(i)))
            .eq(t.car[car + 2..].iter().cloned()));
        t.settle(0);

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                (0..N).for_each(|_| out(&p(9), 0, 0));
            });
            start.wait();
            t.ov = Overlay::new(None);
        });
        assert_eq!(t.calls(), [Call::Stop]);
        assert!(lock(&INBOX).upgrade().is_none());
    }

    #[test]
    fn stale_gen_is_dropped() {
        let mut t = T::new(true);
        let (gen, i0) = t.active();
        let car = t.car.len();
        t.out(gen + 1, &idr(), i0, KEY);
        assert_eq!(t.car.len(), car);
        t.out(gen, &idr(), i0, KEY);
        assert_eq!(t.car.len(), car + 1);
    }

    #[test]
    fn phone_stop_and_start() {
        let mut t = T::new(true);
        t.active();
        t.send(&data(2, &p(2)));
        t.send(&encode(STOP, &Stop::new()));
        assert_eq!(t.calls()[1..], [Call::Stop]);
        // The held cfg and the two AUs in flight die with the media session.
        t.settle(3);
        let toggles = t.toggles();
        t.start();
        t.send(&cfg(&params()));
        t.send(&data(3, &idr()));
        assert_eq!(t.toggles(), toggles);
        assert!(matches!(t.calls()[..], [Call::Start(..), Call::Input(..)]));
    }

    #[test]
    fn starting_gives_up() {
        let mut t = T::new(true);
        t.send(&cfg(&params()));
        t.poll(1);
        t.send(&cfg(&params()));
        t.poll(4);
        assert_eq!(t.toggles(), 2);
        let car = t.car.len();
        t.poll(4);
        assert_eq!(t.car[car..], [cfg(&params())]);
        t.poll(5);
        assert_eq!(t.toggles(), 2);
        t.settle(0);

        want(false);
        t.poll(0);
        want(true);
        t.poll(1);
        t.send(&cfg(&params()));
        t.fail.set(true);
        let car = t.car.len();
        t.send(&data(1, &idr()));
        assert_eq!(t.car[car..], [cfg(&params()), data(1, &idr())]);
        t.poll(5);
        assert_eq!(t.toggles(), 3);
        t.settle(0);
    }

    /// A video config without frame_rate is 60 fps (proto2: the enum's first value), not 30.
    #[test]
    fn omitted_frame_rate_is_60() {
        let mut ov = Overlay::new(None);
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(CH.into());
        let sink = s.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        sink.video_configs.push(VideoConfiguration::new());
        let mut c = VideoConfiguration::new();
        c.set_frame_rate(VideoFrameRateType::VIDEO_FPS_30);
        sink.video_configs.push(c);
        sdr.services.push(s);
        ov.car(0, &mut encode(SDR, &sdr));
        let fps: Vec<i32> = ov.configs.iter().map(|c| c.0).collect();
        assert_eq!(fps, [60, 30]);
    }

    #[test]
    fn always_mode_starts_at_media_start_and_recovers_after_latch() {
        let serial = lock(&SERIAL);
        want(false);
        let fake = Fake::default();
        let mut t = T {
            calls: fake.calls.clone(),
            fail: fake.fail.clone(),
            ov: Overlay::new(Some(Box::new(fake))),
            now: Instant::now(),
            car: Vec::new(),
            phone: Vec::new(),
            fwd: Vec::new(),
            sent: 0,
            acked: 0,
            hu: 0,
            _serial: serial,
        };
        t.ov.set_always(true);
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut s = Service::new();
        s.set_id(CH.into());
        let sink = s.media_sink_service.mut_or_insert_default();
        sink.set_display_type(DisplayType::DISPLAY_TYPE_MAIN);
        let mut c = VideoConfiguration::new();
        c.set_frame_rate(VideoFrameRateType::VIDEO_FPS_30);
        c.set_height_margin(360);
        sink.video_configs.push(c);
        sdr.services.push(s);
        assert!(t.ov.car(0, &mut encode(SDR, &sdr)));
        let mut setup = Setup::new();
        setup.set_type(MediaCodecType::MEDIA_CODEC_VIDEO_H264_BP);
        t.send(&encode(SETUP, &setup));
        t.start();
        t.car.clear();

        // Phone sends CODEC_CONFIG then IDR right after START.
        t.send(&cfg(&params()));
        t.send(&data(1, &idr()));
        match &t.calls()[..] {
            [Call::Start(gen, _, (1920, 1080), 30, 8_000_000, [0, 180, 1920, 720]), Call::Input(_, i0, true)] =>
            {
                t.out(*gen, &params(), 0, PARAMS);
                t.out(*gen, &idr(), *i0, KEY);
            }
            c => panic!("unexpected calls: {c:?}"),
        }
        assert_eq!(t.toggles(), 0);
        t.settle(0);

        // If transcoder start fails once, always mode latches briefly then recovers after DEADLINE.
        t.send(&encode(STOP, &Stop::new()));
        assert_eq!(t.calls(), [Call::Stop]);
        t.fail.set(true);
        t.start();
        t.send(&cfg(&params()));
        t.send(&data(2, &idr()));
        assert!(t.ov.latched);
        t.fail.set(false);
        // Backoff elapses -> poll clears latch and switches back in cleanly.
        t.poll(5);
        assert!(!t.ov.latched);
        assert_eq!(t.ov.state, State::Starting);
    }

    #[test]
    fn stop_then_poll_before_start_does_not_toggle() {
        let mut t = T::new(true);
        t.active();
        let toggles = t.toggles();
        t.send(&encode(STOP, &Stop::new()));
        t.calls();
        t.poll(1);
        assert_eq!(t.toggles(), toggles);
        t.start();
        t.send(&cfg(&params()));
        t.send(&data(3, &idr()));
        assert_eq!(t.toggles(), toggles);
        assert!(matches!(t.calls()[..], [Call::Start(..), Call::Input(..)]));
    }
}
