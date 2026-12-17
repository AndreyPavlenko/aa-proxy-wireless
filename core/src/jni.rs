//! JNI entry points for `me.aap.aaproxy.Native`, `me.aap.aaproxy.Overlay` upcalls and logcat logging.

use crate::mic::{self, MicSink};
use crate::overlay::{self, Codec, FAILED, HDR};
use crate::Opts;
use jni::errors::LogErrorAndDefault;
use jni::objects::{Global, JByteBuffer, JClass, JString};
use jni::strings::JNIStr;
use jni::sys::{jboolean, jint, jlong};
use jni::{jni_sig, jni_str, Env, EnvUnowned, JavaVM};
use log::{warn, Level, LevelFilter, Log, Metadata, Record};
use std::ffi::{c_char, c_int, CStr, CString};
use std::net::TcpStream;
use std::os::fd::FromRawFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Once;

#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

struct Logcat;

impl Log for Logcat {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    // The log macros already filter by max_level.
    fn log(&self, record: &Record) {
        // Android log priorities: VERBOSE=2 .. ERROR=6.
        let prio = match record.level() {
            Level::Trace => 2,
            Level::Debug => 3,
            Level::Info => 4,
            Level::Warn => 5,
            Level::Error => 6,
        };
        let text = CString::new(record.args().to_string().replace('\0', " ")).unwrap_or_default();
        const TAG: &CStr = c"AaProxyCore";
        // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
        unsafe { __android_log_write(prio, TAG.as_ptr(), text.as_ptr()) };
    }

    fn flush(&self) {}
}

fn init_log() {
    static INIT: Once = Once::new();
    static LOGGER: Logcat = Logcat;
    INIT.call_once(|| {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(if cfg!(debug_assertions) {
                LevelFilter::Debug
            } else {
                LevelFilter::Info
            });
        }
    });
}

/// Transcoder backed by the static methods of `me.aap.aaproxy.Overlay`, called on the session thread.
struct Jni {
    vm: JavaVM,
    class: Global<JClass<'static>>,
}

impl Jni {
    /// Runs one upcall in its own local frame (`Native.run` never returns during a session);
    /// None, logged, on failure or a Java exception.
    fn call<T>(
        &self,
        name: &JNIStr,
        f: impl FnOnce(&mut Env, &JClass) -> jni::errors::Result<T>,
    ) -> Option<T> {
        self.vm
            .with_top_local_frame(|env| {
                let res = env.with_local_frame(4, |env| f(env, &self.class));
                if env.exception_check() {
                    env.exception_describe();
                    env.exception_clear();
                }
                res
            })
            .map_err(|e| warn!("overlay: {name}: {e}"))
            .ok()
    }
}

impl Codec for Jni {
    fn start(
        &mut self,
        gen: i32,
        cfg: &[u8],
        (w, h): (i32, i32),
        fps: i32,
        bitrate: i32,
        [vx, vy, vw, vh]: [i32; 4],
    ) -> bool {
        self.call(jni_str!("start"), |env, class| {
            let cfg = env.byte_array_from_slice(cfg)?;
            let args = [
                gen.into(),
                (&cfg).into(),
                w.into(),
                h.into(),
                fps.into(),
                bitrate.into(),
                vx.into(),
                vy.into(),
                vw.into(),
                vh.into(),
            ];
            env.call_static_method(class, jni_str!("start"), jni_sig!("(I[BIIIIIIII)Z"), &args)?
                .z()
        })
        .unwrap_or(false)
    }

    fn input(&mut self, au: &[u8], pts_us: i64, key: bool) -> bool {
        self.call(jni_str!("input"), |env, class| {
            // SAFETY: Kotlin copies the buffer during the call, which `au` outlives; it never writes to it.
            let buf = unsafe { env.new_direct_byte_buffer(au.as_ptr().cast_mut(), au.len()) }?;
            env.call_static_method(
                class,
                jni_str!("input"),
                jni_sig!("(Ljava/nio/ByteBuffer;JZ)V"),
                &[(&buf).into(), pts_us.into(), key.into()],
            )
            .map(drop)
        })
        .is_some()
    }

    fn stop(&mut self) {
        self.call(jni_str!("stop"), |env, class| {
            env.call_static_method(class, jni_str!("stop"), jni_sig!("()V"), &[])
                .map(drop)
        });
    }

    fn screen(&mut self, (w, h): (i32, i32), [vx, vy, vw, vh]: [i32; 4], dpi: i32) {
        self.call(jni_str!("screen"), |env, class| {
            let args = [w, h, vx, vy, vw, vh, dpi].map(Into::into);
            env.call_static_method(class, jni_str!("screen"), jni_sig!("(IIIIIII)V"), &args)
                .map(drop)
        });
    }
}

/// Microphone bridge backed by the static methods of `me.aap.aaproxy.PhoneMic`.
struct JniMic {
    vm: JavaVM,
    class: Global<JClass<'static>>,
}

impl JniMic {
    fn call<T>(
        &self,
        name: &JNIStr,
        f: impl FnOnce(&mut Env, &JClass) -> jni::errors::Result<T>,
    ) -> Option<T> {
        self.vm
            .with_top_local_frame(|env| {
                let res = env.with_local_frame(4, |env| f(env, &self.class));
                if env.exception_check() {
                    env.exception_describe();
                    env.exception_clear();
                }
                res
            })
            .map_err(|e| warn!("mic: {name}: {e}"))
            .ok()
    }
}

impl MicSink for JniMic {
    fn start(&mut self, sample_rate: u32, channels: u8) -> bool {
        self.call(jni_str!("start"), |env, class| {
            let args = [(sample_rate as jint).into(), (channels as jint).into()];
            env.call_static_method(class, jni_str!("start"), jni_sig!("(II)Z"), &args)?
                .z()
        })
        .unwrap_or(false)
    }

    fn stop(&mut self) {
        self.call(jni_str!("stop"), |env, class| {
            env.call_static_method(class, jni_str!("stop"), jni_sig!("()V"), &[])
                .map(drop)
        });
    }
}

/// Pushes one chunk of 16-bit signed LE PCM from `PhoneMic`'s direct ByteBuffer into the ring buffer.
#[no_mangle]
pub extern "system" fn Java_me_aap_aaproxy_Native_micPcm(
    mut env: EnvUnowned,
    _class: JClass,
    buf: JByteBuffer,
    len: jint,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        if let (Ok(ptr), Ok(cap), Ok(len)) = (
            env.get_direct_buffer_address(&buf),
            env.get_direct_buffer_capacity(&buf),
            usize::try_from(len),
        ) {
            if len > 0 && len <= cap {
                // SAFETY: `len <= cap` within the direct ByteBuffer owned by Kotlin for this call.
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                mic::push_pcm(slice);
            }
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

/// Sets whether the overlay is wanted and wakes the current session.
#[no_mangle]
pub extern "system" fn Java_me_aap_aaproxy_Native_overlay(
    _env: EnvUnowned,
    _class: JClass,
    on: jboolean,
) {
    let _ = catch_unwind(|| overlay::want(on));
}

/// One encoder output; copies `[off, off+len)` of the direct `buf`. Called on a codec thread.
#[no_mangle]
pub extern "system" fn Java_me_aap_aaproxy_Native_overlayOutput(
    mut env: EnvUnowned,
    _class: JClass,
    gen: jint,
    buf: JByteBuffer,
    off: jint,
    len: jint,
    pts_us: jlong,
    flags: jint,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let data = (flags & FAILED == 0)
            .then(|| {
                let ptr = env.get_direct_buffer_address(&buf).ok()?;
                let cap = env.get_direct_buffer_capacity(&buf).ok()?;
                let (off, len) = (usize::try_from(off).ok()?, usize::try_from(len).ok()?);
                (off.checked_add(len)? <= cap).then(|| {
                    // The message header goes in front, so the frame is copied once.
                    let mut v = Vec::with_capacity(HDR + len);
                    v.resize(HDR, 0);
                    // SAFETY: the range lies within the buffer's capacity, which Kotlin keeps alive during the call.
                    v.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr.add(off), len) });
                    v
                })
            })
            .flatten();
        if data.is_none() && flags & FAILED == 0 {
            warn!("overlay: bad output buffer");
        }
        // Without data, output() reports FAILED.
        overlay::output(gen, data.unwrap_or_default(), pts_us, flags);
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

/// Runs one session; takes ownership of both fds. Returns null on success, else the error text.
#[no_mangle]
pub extern "system" fn Java_me_aap_aaproxy_Native_run<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass,
    phone_fd: jint,
    car_fd: jint,
    cert_dir: JString<'local>,
    dpi: jint,
    flags: jint,
    diag: jint,
) -> JString<'local> {
    init_log();
    // SAFETY: the caller transfers ownership of two open TCP socket fds.
    let (phone, car) = unsafe {
        (
            TcpStream::from_raw_fd(phone_fd),
            TcpStream::from_raw_fd(car_fd),
        )
    };
    env.with_env(|env| -> jni::errors::Result<_> {
        // App classes resolve only from a Java-initiated call like this one.
        let codec = env
            .find_class(jni_str!("me/aap/aaproxy/Overlay"))
            .and_then(|c| {
                Ok(Jni {
                    class: env.new_global_ref(c)?,
                    vm: env.get_java_vm()?,
                })
            })
            .map_err(|e| {
                env.exception_clear();
                warn!("overlay unavailable: {e}");
            })
            .ok()
            .map(|j| Box::new(j) as Box<dyn Codec>);
        let mic = env
            .find_class(jni_str!("me/aap/aaproxy/PhoneMic"))
            .and_then(|c| {
                Ok(JniMic {
                    class: env.new_global_ref(c)?,
                    vm: env.get_java_vm()?,
                })
            })
            .map_err(|e| {
                env.exception_clear();
                warn!("phone mic unavailable: {e}");
            })
            .ok()
            .map(|m| Box::new(m) as Box<dyn MicSink>);
        let res = match cert_dir.try_to_string(env) {
            Ok(dir) => catch_unwind(AssertUnwindSafe(|| {
                crate::run(
                    phone,
                    car,
                    Path::new(&dir),
                    Opts::from_flags(dpi, flags),
                    diag != 0,
                    codec,
                    mic,
                )
                .map_err(|e| e.to_string())
            }))
            .unwrap_or_else(|p| {
                let msg = p
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| p.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown");
                Err(format!("panic: {msg}"))
            }),
            Err(e) => {
                // try_to_string failure leaves a Java exception pending, which would make new_string fail.
                env.exception_clear();
                Err(format!("certDir: {e}"))
            }
        };
        match res {
            Ok(()) => Ok(JString::null()),
            Err(e) => env.new_string(e),
        }
    })
    .resolve::<LogErrorAndDefault>()
}
