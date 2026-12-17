//! In-place phone microphone PCM bridge for Android Auto's `media_source_service` (mic) channel.
//!
//! Some head units and CarPlay-to-AA dongles (e.g. Ottocast Play2Video Ultra) send valid 16 kHz
//! 16-bit mono PCM frames during voice sessions, but fill them with zeros (silence). When enabled,
//! [`MicBridge`] keeps all protocol framing, timestamps, session IDs, and ACKs untouched while
//! overwriting the incoming PCM bytes with live samples captured from the phone's microphone.

use crate::protos::{
    MediaCodecType, MediaMessageId, MicrophoneRequest, ServiceDiscoveryResponse,
};
use log::{info, warn};
use protobuf::Message;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

/// Platform microphone sink controlled by [`MicBridge`] (implemented via JNI in Android).
pub trait MicSink: Send {
    /// Starts capturing 16-bit signed LE PCM at `sample_rate` Hz with `channels` channels.
    /// Returns false if capture could not start (e.g. permission denied); car audio stays intact.
    fn start(&mut self, sample_rate: u32, channels: u8) -> bool;

    /// Stops any active microphone capture and releases the hardware device.
    fn stop(&mut self);
}

/// Cap buffered PCM at ~512 ms of 16 kHz 16-bit mono so latency never drifts.
const MAX_BUF: usize = 16_384;

const MEDIA_DATA: u16 = MediaMessageId::MEDIA_MESSAGE_DATA as u16;
const MEDIA_NO_TS: u16 = MediaMessageId::MEDIA_MESSAGE_CODEC_CONFIG as u16;
const MIC_REQUEST: u16 = MediaMessageId::MEDIA_MESSAGE_MICROPHONE_REQUEST as u16;

static MIC_BUF: OnceLock<Arc<Mutex<VecDeque<u8>>>> = OnceLock::new();

fn global_buf() -> Arc<Mutex<VecDeque<u8>>> {
    MIC_BUF
        .get_or_init(|| Arc::new(Mutex::new(VecDeque::with_capacity(MAX_BUF))))
        .clone()
}

fn push_into(buf: &Mutex<VecDeque<u8>>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    guard.extend(bytes);
    if guard.len() > MAX_BUF {
        // Round drain up to a 4-byte boundary so 16-bit mono (2B) and stereo (4B) samples stay aligned.
        let excess = guard.len() - MAX_BUF;
        let drop_len = ((excess + 3) & !3).min(guard.len());
        guard.drain(..drop_len);
    }
}

/// Appends captured phone PCM bytes into the shared ring buffer.
pub fn push_pcm(bytes: &[u8]) {
    push_into(&global_buf(), bytes);
}

/// Clears any stale PCM bytes from the shared ring buffer.
pub fn clear_pcm() {
    global_buf().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub struct MicBridge {
    enabled: bool,
    sink: Option<Box<dyn MicSink>>,
    ch: Option<u8>,
    sample_rate: u32,
    channels: u8,
    bits: u8,
    pcm_codec: bool,
    active: bool,
    logged_first: bool,
    frames: u64,
    real_bytes: u64,
    peak_abs: i16,
    buf: Arc<Mutex<VecDeque<u8>>>,
}

impl MicBridge {
    pub fn new(enabled: bool, sink: Option<Box<dyn MicSink>>) -> Self {
        Self::with_buffer(enabled, sink, global_buf())
    }

    pub fn with_buffer(
        enabled: bool,
        sink: Option<Box<dyn MicSink>>,
        buf: Arc<Mutex<VecDeque<u8>>>,
    ) -> Self {
        Self {
            enabled,
            sink,
            ch: None,
            sample_rate: 16_000,
            channels: 1,
            bits: 16,
            pcm_codec: true,
            active: false,
            logged_first: false,
            frames: 0,
            real_bytes: 0,
            peak_abs: 0,
            buf,
        }
    }

    /// Returns the discovered mic channel id when bridging is enabled and supported.
    pub fn channel(&self) -> Option<u8> {
        if self.enabled && self.pcm_codec && self.sink.is_some() {
            self.ch
        } else {
            None
        }
    }

    /// Discovers the car's `media_source_service` channel and PCM format from SDR.
    pub fn on_sdr(&mut self, sdr: &ServiceDiscoveryResponse) {
        let Some(svc) = sdr
            .services
            .iter()
            .find(|s| s.media_source_service.is_some())
        else {
            return;
        };
        let Some(src) = svc.media_source_service.as_ref() else {
            return;
        };
        self.ch = u8::try_from(svc.id()).ok();
        self.pcm_codec = src.available_type() == MediaCodecType::MEDIA_CODEC_AUDIO_PCM;
        self.sample_rate = 16_000;
        self.channels = 1;
        self.bits = 16;
        if let Some(cfg) = src.audio_config.as_ref() {
            if cfg.sampling_rate() != 0 {
                self.sample_rate = cfg.sampling_rate();
            }
            if cfg.number_of_channels() != 0 {
                self.channels = cfg.number_of_channels().min(2) as u8;
            }
            if cfg.number_of_bits() != 0 {
                self.bits = cfg.number_of_bits() as u8;
            }
        }
        if self.enabled {
            info!(
                "mic: discovered ch={:?} codec={:?} {}Hz {}ch {}bit",
                self.ch,
                src.available_type(),
                self.sample_rate,
                self.channels,
                self.bits
            );
        }
    }

    /// Inspects phone->car messages on the mic channel for `MICROPHONE_REQUEST(open=true/false)`.
    pub fn on_phone(&mut self, ch: u8, msg: &[u8]) {
        if self.channel() != Some(ch) || msg.len() < 2 {
            return;
        }
        if u16::from_be_bytes([msg[0], msg[1]]) != MIC_REQUEST {
            return;
        }
        let Ok(req) = MicrophoneRequest::parse_from_bytes(&msg[2..]) else {
            return;
        };
        if req.open() {
            if self.active {
                self.stop_active();
            }
            self.buf.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.logged_first = false;
            self.frames = 0;
            self.real_bytes = 0;
            self.peak_abs = 0;
            if self
                .sink
                .as_mut()
                .is_some_and(|s| s.start(self.sample_rate, self.channels))
            {
                self.active = true;
                info!(
                    "mic: phone mic started ({}Hz {}ch)",
                    self.sample_rate, self.channels
                );
            } else {
                warn!("mic: phone mic unavailable, keeping car mic");
            }
        } else {
            self.stop_active();
        }
    }

    /// Overwrites incoming car->phone mic PCM payloads in-place while active.
    pub fn on_car(&mut self, ch: u8, msg: &mut [u8]) {
        if !self.active || self.channel() != Some(ch) || self.bits != 16 || msg.len() < 2 {
            return;
        }
        let id = u16::from_be_bytes([msg[0], msg[1]]);
        let hdr = match id {
            MEDIA_DATA if msg.len() > 10 => 10,
            MEDIA_NO_TS if msg.len() > 2 => 2,
            _ => return,
        };
        let frame_align = usize::from(self.channels.max(1)) * 2;
        let pcm = &mut msg[hdr..];
        let usable = pcm.len() - (pcm.len() % frame_align);
        if usable < frame_align {
            return;
        }
        let copied = {
            let mut guard = self.buf.lock().unwrap_or_else(|e| e.into_inner());
            let avail = guard.len() - (guard.len() % frame_align);
            let n = usable.min(avail);
            for slot in &mut pcm[..n] {
                *slot = guard.pop_front().unwrap();
            }
            n
        };
        pcm[copied..].fill(0);
        self.frames += 1;
        self.real_bytes += copied as u64;
        for sample in pcm[..copied].chunks_exact(2) {
            let v = i16::from_le_bytes([sample[0], sample[1]]).saturating_abs();
            if v > self.peak_abs {
                self.peak_abs = v;
            }
        }
        if !self.logged_first {
            self.logged_first = true;
            info!(
                "mic: bridging car frame id={id} hdr={hdr} pcm={}B",
                pcm.len()
            );
        }
    }

    fn stop_active(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(sink) = self.sink.as_mut() {
            sink.stop();
        }
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).clear();
        info!(
            "mic: phone mic stopped (frames={} real={}B peak={})",
            self.frames, self.real_bytes, self.peak_abs
        );
    }
}

impl Drop for MicBridge {
    fn drop(&mut self) {
        self.stop_active();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::{AudioConfiguration, MediaSourceService, MicrophoneResponse, Service};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeSink {
        allow_start: bool,
        starts: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        running: Arc<AtomicBool>,
        last_rate: Arc<Mutex<(u32, u8)>>,
    }

    impl FakeSink {
        fn new(allow_start: bool) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicBool>, Arc<Mutex<(u32, u8)>>) {
            let starts = Arc::new(AtomicUsize::new(0));
            let stops = Arc::new(AtomicUsize::new(0));
            let running = Arc::new(AtomicBool::new(false));
            let last_rate = Arc::new(Mutex::new((0, 0)));
            (
                Self {
                    allow_start,
                    starts: starts.clone(),
                    stops: stops.clone(),
                    running: running.clone(),
                    last_rate: last_rate.clone(),
                },
                starts,
                stops,
                running,
                last_rate,
            )
        }
    }

    impl MicSink for FakeSink {
        fn start(&mut self, sample_rate: u32, channels: u8) -> bool {
            self.starts.fetch_add(1, Ordering::SeqCst);
            *self.last_rate.lock().unwrap() = (sample_rate, channels);
            if self.allow_start {
                self.running.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        }

        fn stop(&mut self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.running.store(false, Ordering::SeqCst);
        }
    }

    fn make_sdr(ch: i32, codec: MediaCodecType, cfg: Option<(u32, u32, u32)>) -> ServiceDiscoveryResponse {
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut svc = Service::new();
        svc.set_id(ch);
        let mut ms = MediaSourceService::new();
        ms.set_available_type(codec);
        if let Some((rate, bits, chans)) = cfg {
            let mut ac = AudioConfiguration::new();
            ac.set_sampling_rate(rate);
            ac.set_number_of_bits(bits);
            ac.set_number_of_channels(chans);
            ms.audio_config = protobuf::MessageField::some(ac);
        }
        svc.media_source_service = protobuf::MessageField::some(ms);
        sdr.services.push(svc);
        sdr
    }

    fn mic_req(open: bool) -> Vec<u8> {
        let mut r = MicrophoneRequest::new();
        r.set_open(open);
        let mut out = MIC_REQUEST.to_be_bytes().to_vec();
        r.write_to_vec(&mut out).unwrap();
        out
    }

    #[test]
    fn sdr_discovers_pcm_and_ignores_non_pcm() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let (sink, _, _, _, last_rate) = FakeSink::new(true);
        let mut bridge = MicBridge::with_buffer(true, Some(Box::new(sink)), buf);

        bridge.on_sdr(&make_sdr(7, MediaCodecType::MEDIA_CODEC_AUDIO_PCM, None));
        assert_eq!(bridge.channel(), Some(7));
        bridge.on_phone(7, &mic_req(true));
        assert_eq!(*last_rate.lock().unwrap(), (16_000, 1));

        bridge.on_sdr(&make_sdr(
            9,
            MediaCodecType::MEDIA_CODEC_AUDIO_PCM,
            Some((48_000, 16, 2)),
        ));
        assert_eq!(bridge.channel(), Some(9));
        bridge.on_phone(9, &mic_req(true));
        assert_eq!(*last_rate.lock().unwrap(), (48_000, 2));

        bridge.on_sdr(&make_sdr(
            7,
            MediaCodecType::MEDIA_CODEC_AUDIO_AAC_LC,
            Some((16_000, 16, 1)),
        ));
        assert_eq!(bridge.channel(), None);
    }

    #[test]
    fn replaces_timestamped_data_and_zero_pads_shortfall() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let (sink, starts, stops, _, _) = FakeSink::new(true);
        let mut bridge = MicBridge::with_buffer(true, Some(Box::new(sink)), buf.clone());
        bridge.on_sdr(&make_sdr(7, MediaCodecType::MEDIA_CODEC_AUDIO_PCM, None));

        // Stale bytes before open must be cleared on open=true.
        push_into(&buf, &[0x99; 8]);
        bridge.on_phone(7, &mic_req(true));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(buf.lock().unwrap().is_empty());

        push_into(&buf, &[0x10, 0x20, 0x30, 0x40]);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MEDIA_DATA.to_be_bytes());
        let ts = 0x0102_0304_0506_0708u64.to_be_bytes();
        frame.extend_from_slice(&ts);
        frame.extend_from_slice(&[0xaa; 8]);

        bridge.on_car(7, &mut frame);
        assert_eq!(&frame[..2], &MEDIA_DATA.to_be_bytes());
        assert_eq!(&frame[2..10], &ts);
        assert_eq!(&frame[10..14], &[0x10, 0x20, 0x30, 0x40]);
        assert_eq!(&frame[14..18], &[0, 0, 0, 0]);
        assert_eq!(bridge.peak_abs, i16::from_le_bytes([0x30, 0x40]));

        bridge.on_phone(7, &mic_req(false));
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn replaces_untimestamped_media_and_preserves_control_responses() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let (sink, _, _, _, _) = FakeSink::new(true);
        let mut bridge = MicBridge::with_buffer(true, Some(Box::new(sink)), buf.clone());
        bridge.on_sdr(&make_sdr(7, MediaCodecType::MEDIA_CODEC_AUDIO_PCM, None));
        bridge.on_phone(7, &mic_req(true));

        push_into(&buf, &[0x01, 0x02, 0x03, 0x04]);
        let mut frame = vec![0x00, 0x01, 0xff, 0xff, 0xff, 0xff];
        bridge.on_car(7, &mut frame);
        assert_eq!(frame, vec![0x00, 0x01, 0x01, 0x02, 0x03, 0x04]);

        // MICROPHONE_RESPONSE must never be overwritten.
        let mut resp = MicrophoneResponse::new();
        resp.set_status(0);
        resp.set_session_id(42);
        let mut resp_msg = (MediaMessageId::MEDIA_MESSAGE_MICROPHONE_RESPONSE as u16)
            .to_be_bytes()
            .to_vec();
        resp.write_to_vec(&mut resp_msg).unwrap();
        let orig = resp_msg.clone();
        push_into(&buf, &[0x55; 16]);
        bridge.on_car(7, &mut resp_msg);
        assert_eq!(resp_msg, orig);
    }

    #[test]
    fn unavailable_sink_leaves_car_audio_untouched() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let (sink, starts, stops, _, _) = FakeSink::new(false);
        let mut bridge = MicBridge::with_buffer(true, Some(Box::new(sink)), buf.clone());
        bridge.on_sdr(&make_sdr(7, MediaCodecType::MEDIA_CODEC_AUDIO_PCM, None));
        bridge.on_phone(7, &mic_req(true));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 0);

        let mut frame = vec![0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 1, 0x11, 0x22, 0x33, 0x44];
        let orig = frame.clone();
        bridge.on_car(7, &mut frame);
        assert_eq!(frame, orig);
    }

    #[test]
    fn overflow_cap_keeps_4_byte_alignment() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let chunk: Vec<u8> = (0..(MAX_BUF + 10)).map(|i| (i % 4) as u8).collect();
        push_into(&buf, &chunk);
        let guard = buf.lock().unwrap();
        assert!(guard.len() <= MAX_BUF);
        assert_eq!(guard[0], 0);
        assert_eq!(guard[1], 1);
        assert_eq!(guard[2], 2);
        assert_eq!(guard[3], 3);
    }

    #[test]
    fn drop_stops_active_sink() {
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let (sink, _, stops, running, _) = FakeSink::new(true);
        {
            let mut bridge = MicBridge::with_buffer(true, Some(Box::new(sink)), buf);
            bridge.on_sdr(&make_sdr(7, MediaCodecType::MEDIA_CODEC_AUDIO_PCM, None));
            bridge.on_phone(7, &mic_req(true));
            assert!(running.load(Ordering::SeqCst));
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert!(!running.load(Ordering::SeqCst));
    }
}
