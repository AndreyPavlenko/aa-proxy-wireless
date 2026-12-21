//! Pull-based phone microphone PCM bridge for Android Auto voice commands.
//!
//! When enabled (`FLAG_PHONE_MIC`), `Patcher` discovers the car's PCM `media_source_service`
//! channel and audio config during `ServiceDiscoveryResponse`. When Android Auto opens the
//! microphone (`MEDIA_MESSAGE_MICROPHONE_REQUEST`), the bridge starts the platform `MicSink`
//! (`PhoneMic`, backed by Android's `AudioRecord` ring buffer) and substitutes phone PCM directly
//! into each incoming car->phone audio frame, zero-filling any shortfall.

use crate::protos::MediaMessageId::{MEDIA_MESSAGE_DATA, MEDIA_MESSAGE_MICROPHONE_REQUEST};
use crate::protos::{MediaCodecType, MicrophoneRequest, ServiceDiscoveryResponse};
use log::{info, warn};
use protobuf::Message;

const MEDIA_DATA: u16 = MEDIA_MESSAGE_DATA as u16;
/// On raw PCM `media_source_service` channels (no codec config), AA uses 0x0001 for untimestamped PCM frames.
const MEDIA_NO_TS: u16 = 0x0001;
const MIC_REQUEST: u16 = MEDIA_MESSAGE_MICROPHONE_REQUEST as u16;
const TS_HDR: usize = 10; // [msg_id: u16][timestamp: u64]
const NO_TS_HDR: usize = 2; // [msg_id: u16]

/// Microphone channel and PCM format discovered from `ServiceDiscoveryResponse`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicConfig {
    pub channel: u8,
    pub sample_rate: u32,
    pub channels: u8,
}

/// Platform microphone capture sink (backed by `PhoneMic` on Android).
pub trait MicSink: Send {
    fn start(&mut self, sample_rate: u32, channels: u8) -> bool;
    /// Non-blocking pull of up to `dst.len()` bytes of 16-bit LE PCM; returns bytes written.
    fn read(&mut self, dst: &mut [u8]) -> usize;
    fn stop(&mut self);
}

/// Discovers the car's PCM microphone service channel and audio format from `sdr`.
pub fn discover_sdr(sdr: &ServiceDiscoveryResponse) -> Option<MicConfig> {
    for svc in &sdr.services {
        let Some(src) = svc.media_source_service.as_ref() else {
            continue;
        };
        if src.available_type() != MediaCodecType::MEDIA_CODEC_AUDIO_PCM {
            continue;
        }
        let Ok(ch) = u8::try_from(svc.id()) else {
            continue;
        };
        let (sample_rate, channels) = match src.audio_config.as_ref() {
            Some(c) => {
                let bits = c.number_of_bits();
                if bits != 0 && bits != 16 {
                    warn!("mic: skipping unsupported {bits}-bit PCM source ch={ch}");
                    continue;
                }
                let chs = if c.number_of_channels() > 0 {
                    c.number_of_channels()
                } else {
                    1
                };
                if chs > 2 {
                    warn!("mic: skipping unsupported {chs}-channel PCM source ch={ch}");
                    continue;
                }
                let rate = if c.sampling_rate() > 0 {
                    c.sampling_rate()
                } else {
                    16_000
                };
                (rate, chs as u8)
            }
            None => (16_000, 1),
        };
        info!("mic: discovered PCM source ch={ch} {sample_rate}Hz chs={channels}");
        return Some(MicConfig {
            channel: ch,
            sample_rate,
            channels,
        });
    }
    None
}

pub struct MicBridge {
    enabled: bool,
    sink: Option<Box<dyn MicSink>>,
    cfg: Option<MicConfig>,
    active: bool,
}

impl MicBridge {
    pub fn new(enabled: bool, sink: Option<Box<dyn MicSink>>) -> Self {
        Self {
            enabled,
            sink,
            cfg: None,
            active: false,
        }
    }

    pub fn channel(&self) -> Option<u8> {
        if !self.enabled {
            return None;
        }
        self.cfg.map(|c| c.channel)
    }

    /// Applies the PCM microphone config discovered by [`discover_sdr`].
    pub fn configure(&mut self, cfg: MicConfig) {
        if self.enabled {
            self.cfg = Some(cfg);
        }
    }

    /// The phone restarted on the same car session: stop any active phone mic capture while
    /// keeping the car's discovered mic channel and audio config.
    pub fn restart(&mut self) {
        if self.active {
            self.active = false;
            if let Some(sink) = self.sink.as_mut() {
                sink.stop();
            }
            info!("mic: stopped phone audio bridge on Android Auto restart");
        }
    }

    /// Observes phone->car control messages on the mic channel to start/stop capture.
    pub fn on_phone(&mut self, ch: u8, msg: &[u8]) {
        if !self.enabled || self.channel() != Some(ch) {
            return;
        }
        let Some(&id_bytes) = msg.first_chunk::<2>() else {
            return;
        };
        if u16::from_be_bytes(id_bytes) != MIC_REQUEST {
            return;
        }
        let Ok(req) = MicrophoneRequest::parse_from_bytes(&msg[2..]) else {
            return;
        };
        if req.open() {
            if !self.active {
                let Some(cfg) = self.cfg else {
                    return;
                };
                if let Some(sink) = self.sink.as_mut() {
                    if sink.start(cfg.sample_rate, cfg.channels) {
                        self.active = true;
                        info!(
                            "mic: bridging phone audio ({}Hz ch={})",
                            cfg.sample_rate, cfg.channels
                        );
                    } else {
                        warn!("mic: PhoneMic failed to start; forwarding car audio");
                    }
                }
            }
        } else if self.active {
            self.active = false;
            if let Some(sink) = self.sink.as_mut() {
                sink.stop();
            }
            info!("mic: stopped phone audio bridge");
        }
    }

    /// Replaces car->phone PCM payloads with pulled phone PCM while the mic session is active.
    pub fn on_car(&mut self, ch: u8, msg: &mut [u8]) {
        if !self.active || self.channel() != Some(ch) {
            return;
        }
        let Some(&id_bytes) = msg.first_chunk::<2>() else {
            return;
        };
        let hdr = match u16::from_be_bytes(id_bytes) {
            MEDIA_DATA if msg.len() > TS_HDR => TS_HDR,
            MEDIA_NO_TS if msg.len() > NO_TS_HDR => NO_TS_HDR,
            _ => return,
        };
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        let pcm = &mut msg[hdr..];
        let n = sink.read(pcm).min(pcm.len());
        if n < pcm.len() {
            pcm[n..].fill(0);
        }
    }
}

impl Drop for MicBridge {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            if let Some(sink) = self.sink.as_mut() {
                sink.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protos::Service;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct FakeSink {
        ok: bool,
        pcm: VecDeque<u8>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl MicSink for FakeSink {
        fn start(&mut self, _rate: u32, _ch: u8) -> bool {
            self.events
                .lock()
                .unwrap()
                .push(if self.ok { "start" } else { "fail" });
            self.ok
        }

        fn read(&mut self, dst: &mut [u8]) -> usize {
            let n = dst.len().min(self.pcm.len());
            for b in &mut dst[..n] {
                *b = self.pcm.pop_front().unwrap();
            }
            n
        }

        fn stop(&mut self) {
            self.events.lock().unwrap().push("stop");
        }
    }

    fn mic_req(open: bool) -> Vec<u8> {
        let mut r = MicrophoneRequest::new();
        r.set_open(open);
        r.set_anc_enabled(false);
        r.set_ec_enabled(false);
        r.set_max_unacked(1);
        let mut out = MIC_REQUEST.to_be_bytes().to_vec();
        r.write_to_vec(&mut out).unwrap();
        out
    }

    #[test]
    fn sdr_discovers_pcm_and_ignores_non_pcm() {
        let mut sdr = ServiceDiscoveryResponse::new();
        let mut aac = Service::new();
        aac.set_id(5);
        aac.media_source_service
            .mut_or_insert_default()
            .set_available_type(MediaCodecType::MEDIA_CODEC_AUDIO_AAC_LC);
        sdr.services.push(aac);

        let mut pcm = Service::new();
        pcm.set_id(6);
        let src = pcm.media_source_service.mut_or_insert_default();
        src.set_available_type(MediaCodecType::MEDIA_CODEC_AUDIO_PCM);
        let ac = src.audio_config.mut_or_insert_default();
        ac.set_sampling_rate(16_000);
        ac.set_number_of_channels(1);
        sdr.services.push(pcm);

        assert_eq!(
            discover_sdr(&sdr),
            Some(MicConfig {
                channel: 6,
                sample_rate: 16_000,
                channels: 1,
            })
        );
    }

    #[test]
    fn replaces_timestamped_data_and_zero_pads_shortfall() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink {
            ok: true,
            pcm: VecDeque::from(vec![1, 2, 3, 4]),
            events: events.clone(),
        };
        let mut b = MicBridge::new(true, Some(Box::new(sink)));
        b.configure(MicConfig {
            channel: 6,
            sample_rate: 16_000,
            channels: 1,
        });
        b.on_phone(6, &mic_req(true));

        let mut frame = MEDIA_DATA.to_be_bytes().to_vec();
        frame.extend_from_slice(&42u64.to_be_bytes());
        frame.extend_from_slice(&[9, 9, 9, 9, 9, 9]);
        b.on_car(6, &mut frame);

        assert_eq!(&frame[2..10], &42u64.to_be_bytes());
        assert_eq!(&frame[10..], &[1, 2, 3, 4, 0, 0]);

        b.on_phone(6, &mic_req(false));
        assert_eq!(*events.lock().unwrap(), vec!["start", "stop"]);
    }

    #[test]
    fn replaces_untimestamped_and_preserves_control_frames() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink {
            ok: true,
            pcm: VecDeque::from(vec![7, 8, 9, 10]),
            events,
        };
        let mut b = MicBridge::new(true, Some(Box::new(sink)));
        b.configure(MicConfig {
            channel: 6,
            sample_rate: 16_000,
            channels: 1,
        });
        b.on_phone(6, &mic_req(true));

        let mut frame = MEDIA_NO_TS.to_be_bytes().to_vec();
        frame.extend_from_slice(&[0, 0, 0, 0]);
        b.on_car(6, &mut frame);
        assert_eq!(&frame[2..], &[7, 8, 9, 10]);

        let mut ctrl = vec![0x80, 0x06, 0xAA, 0xBB];
        b.on_car(6, &mut ctrl);
        assert_eq!(ctrl, vec![0x80, 0x06, 0xAA, 0xBB]);
    }

    #[test]
    fn failed_start_leaves_car_audio_untouched_and_drop_stops_active() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink {
            ok: false,
            pcm: VecDeque::from(vec![1, 2]),
            events: events.clone(),
        };
        let mut b = MicBridge::new(true, Some(Box::new(sink)));
        b.configure(MicConfig {
            channel: 6,
            sample_rate: 16_000,
            channels: 1,
        });
        b.on_phone(6, &mic_req(true));
        let mut frame = MEDIA_NO_TS.to_be_bytes().to_vec();
        frame.extend_from_slice(&[5, 6]);
        b.on_car(6, &mut frame);
        assert_eq!(&frame[2..], &[5, 6]);
        drop(b);
        assert_eq!(*events.lock().unwrap(), vec!["fail"]);

        let events2 = Arc::new(Mutex::new(Vec::new()));
        let sink2 = FakeSink {
            ok: true,
            pcm: VecDeque::new(),
            events: events2.clone(),
        };
        let mut b2 = MicBridge::new(true, Some(Box::new(sink2)));
        b2.configure(MicConfig {
            channel: 6,
            sample_rate: 16_000,
            channels: 1,
        });
        b2.on_phone(6, &mic_req(true));
        drop(b2);
        assert_eq!(*events2.lock().unwrap(), vec!["start", "stop"]);
    }
}
