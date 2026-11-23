//! JNI entry point for `me.aap.aaproxy.Native` and logcat logging.

use crate::Opts;
use jni::objects::{JClass, JString};
use jni::sys::{jint, jstring};
use jni::JNIEnv;
use log::{Level, LevelFilter, Log, Metadata, Record};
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

/// Runs one session; takes ownership of both fds. Returns null on success, else the error text.
#[no_mangle]
pub extern "system" fn Java_me_aap_aaproxy_Native_run(
    mut env: JNIEnv,
    _class: JClass,
    phone_fd: jint,
    car_fd: jint,
    cert_dir: JString,
    dpi: jint,
    flags: jint,
    diag: jint,
) -> jstring {
    init_log();
    // SAFETY: the caller transfers ownership of two open TCP socket fds.
    let (phone, car) = unsafe {
        (
            TcpStream::from_raw_fd(phone_fd),
            TcpStream::from_raw_fd(car_fd),
        )
    };
    let res = match env.get_string(&cert_dir).map(String::from) {
        Ok(dir) => catch_unwind(AssertUnwindSafe(|| {
            crate::run(
                phone,
                car,
                Path::new(&dir),
                Opts::from_flags(dpi, flags),
                diag != 0,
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
            // get_string failure leaves a Java exception pending, which would make new_string fail.
            let _ = env.exception_clear();
            Err(format!("certDir: {e}"))
        }
    };
    match res {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => env
            .new_string(e)
            .map_or(std::ptr::null_mut(), |s| s.into_raw()),
    }
}
