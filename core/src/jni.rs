//! JNI entry points for `me.aap.aaproxy.Native`, `me.aap.aaproxy.Overlay` upcalls and logcat logging.

use crate::mic::MicSink;
use crate::nav::NavSink;
use crate::overlay::{self, Codec, FAILED, HDR};
use crate::patch::{FLAG_NAV_HUD, FLAG_PHONE_MIC};
use crate::Opts;
use jni::errors::LogErrorAndDefault;
use jni::objects::{Global, JByteArray, JByteBuffer, JClass, JString};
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
    tag: &'static str,
}

impl Jni {
    /// Wraps a Java class resolved during a Java-initiated call (like `Native.run`, the only kind that
    /// sees app classes); None, logged, on failure.
    fn new(env: &mut Env, class: &JClass, tag: &'static str) -> Option<Self> {
        let jni = (|| {
            Ok::<_, jni::errors::Error>(Jni {
                class: env.new_global_ref(class)?,
                vm: env.get_java_vm()?,
                tag,
            })
        })();
        jni.map_err(|e| warn!("{tag} unavailable: {e}")).ok()
    }

    /// Runs one upcall in its own local frame (`Native.run` never returns during a session);
    /// None, logged, on failure or a Java exception.
    fn call<T>(
        &self,
        name: &JNIStr,
        f: impl FnOnce(&mut Env, &JClass) -> jni::errors::Result<T>,
    ) -> Option<T> {
        self.upcall(name, true, f)
    }

    /// [`Self::call`]; a Java exception is described only if `describe`.
    fn upcall<T>(
        &self,
        name: &JNIStr,
        describe: bool,
        f: impl FnOnce(&mut Env, &JClass) -> jni::errors::Result<T>,
    ) -> Option<T> {
        self.vm
            .with_top_local_frame(|env| {
                let res = env.with_local_frame(4, |env| f(env, &self.class));
                if env.exception_check() {
                    if describe {
                        env.exception_describe();
                    }
                    env.exception_clear();
                }
                res
            })
            .map_err(|e| warn!("{}: {name}: {e}", self.tag))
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

/// Navigation messages for `Overlay.nav`, called on the session thread.
struct NavJni(Jni);

impl NavJni {
    /// None if `Overlay` has no `nav`: then no navigation channel is declared.
    fn new(env: &mut Env, class: &JClass) -> Option<Self> {
        if env
            .get_static_method_id(class, jni_str!("nav"), jni_sig!("(I[B)V"))
            .is_err()
        {
            env.exception_clear();
            return None;
        }
        Jni::new(env, class, "nav").map(Self)
    }
}

impl NavSink for NavJni {
    fn nav(&mut self, id: u16, body: Option<&[u8]>) -> bool {
        // Not described: an exception's text may carry navigation data
        self.0
            .upcall(jni_str!("nav"), false, |env, class| {
                // Null for a reset: no array to allocate
                let body = match body {
                    Some(b) => env.byte_array_from_slice(b)?,
                    None => JByteArray::null(),
                };
                env.call_static_method(
                    class,
                    jni_str!("nav"),
                    jni_sig!("(I[B)V"),
                    &[i32::from(id).into(), (&body).into()],
                )
                .map(drop)
            })
            .is_some()
    }
}

/// Pull-based phone microphone capture backed by `me.aap.aaproxy.PhoneMic`, reusing [`Jni`].
struct MicJni(Jni);

impl MicSink for MicJni {
    fn start(&mut self, sample_rate: u32, channels: u8) -> bool {
        self.0
            .call(jni_str!("start"), |env, class| {
                let args = [(sample_rate as jint).into(), (channels as jint).into()];
                env.call_static_method(class, jni_str!("start"), jni_sig!("(II)Z"), &args)?
                    .z()
            })
            .unwrap_or(false)
    }

    fn read(&mut self, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        self.0
            .call(jni_str!("read"), |env, class| {
                // SAFETY: `dst` stays valid for the duration of the synchronous JNI call.
                let buf = unsafe { env.new_direct_byte_buffer(dst.as_mut_ptr(), dst.len())? };
                let n = env
                    .call_static_method(
                        class,
                        jni_str!("read"),
                        jni_sig!("(Ljava/nio/ByteBuffer;)I"),
                        &[(&buf).into()],
                    )?
                    .i()?;
                Ok(usize::try_from(n).unwrap_or(0).min(dst.len()))
            })
            .unwrap_or(0)
    }

    fn stop(&mut self) {
        self.0.call(jni_str!("stop"), |env, class| {
            env.call_static_method(class, jni_str!("stop"), jni_sig!("()V"), &[])
                .map(drop)
        });
    }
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
        let overlay = env
            .find_class(jni_str!("me/aap/aaproxy/Overlay"))
            .map_err(|e| {
                env.exception_clear();
                warn!("overlay unavailable: {e}");
            })
            .ok();
        let codec = overlay
            .as_ref()
            .and_then(|c| Jni::new(env, c, "overlay"))
            .map(|j| Box::new(j) as Box<dyn Codec>);
        // Resolved before the session, which declares the channel only with a receiver
        let nav = overlay
            .as_ref()
            .filter(|_| flags & FLAG_NAV_HUD != 0)
            .and_then(|c| NavJni::new(env, c))
            .map(|n| Box::new(n) as Box<dyn NavSink>);
        let mic = (flags & FLAG_PHONE_MIC != 0)
            .then(|| {
                env.find_class(jni_str!("me/aap/aaproxy/PhoneMic"))
                    .map_err(|e| {
                        env.exception_clear();
                        warn!("phone mic unavailable: {e}");
                    })
                    .ok()
                    .and_then(|c| Jni::new(env, &c, "mic"))
                    .map(|j| Box::new(MicJni(j)) as Box<dyn MicSink>)
            })
            .flatten();
        let res = match cert_dir.try_to_string(env) {
            Ok(dir) => catch_unwind(AssertUnwindSafe(|| {
                crate::run(
                    phone,
                    car,
                    Path::new(&dir),
                    Opts::from_flags(dpi, flags),
                    diag != 0,
                    codec,
                    nav,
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
