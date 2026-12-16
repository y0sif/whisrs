//! The engine's log: `LEVEL message` lines on stderr (`ERROR`, `WARN`,
//! `INFO`, `DEBUG`), one per line of a message, for whisrsd to re-emit.
//!
//! The native library's messages and ggml's come through the same lines:
//! [`route_native`] installs the sink. (`transcribe_cpp::init_logging` would
//! hand them to the `log` crate, which drops them unless a logger is
//! installed.)

use std::ffi::{c_char, c_void, CStr};
use std::fmt::Display;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

use transcribe_cpp::sys::{transcribe_log_level as Level, transcribe_log_set};

pub fn error(message: impl Display) {
    emit("ERROR", &message.to_string());
}

pub fn warn(message: impl Display) {
    emit("WARN", &message.to_string());
}

pub fn info(message: impl Display) {
    emit("INFO", &message.to_string());
}

pub fn debug(message: impl Display) {
    emit("DEBUG", &message.to_string());
}

/// Send the native library's messages, and ggml's, to the log. Called once,
/// before any model or thread exists, as the library requires.
pub fn route_native() {
    // SAFETY: the callback stays valid for the life of the process and takes
    // no userdata; this runs once, before any native thread exists.
    unsafe { transcribe_log_set(Some(native), std::ptr::null_mut()) };
}

fn emit(level: &str, message: &str) {
    let mut stderr = std::io::stderr().lock();
    for line in message.lines().filter(|line| !line.trim().is_empty()) {
        // Nowhere to report a failed write to stderr.
        let _ = writeln!(stderr, "{level} {line}");
    }
}

/// The level of the last native message, for a `CONT` fragment that
/// continues it.
static LAST_LEVEL: AtomicU32 = AtomicU32::new(Level::TRANSCRIBE_LOG_LEVEL_INFO.0);

/// The native log sink. It may run on any thread, a ggml worker's too.
unsafe extern "C" fn native(level: Level, message: *const c_char, _userdata: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the library passes a NUL-terminated string valid for this call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let level = if level == Level::TRANSCRIBE_LOG_LEVEL_CONT {
        Level(LAST_LEVEL.load(Ordering::Relaxed))
    } else {
        LAST_LEVEL.store(level.0, Ordering::Relaxed);
        level
    };
    let tag = match level {
        Level::TRANSCRIBE_LOG_LEVEL_ERROR => "ERROR",
        Level::TRANSCRIBE_LOG_LEVEL_WARN => "WARN",
        Level::TRANSCRIBE_LOG_LEVEL_INFO => "INFO",
        Level::TRANSCRIBE_LOG_LEVEL_DEBUG => "DEBUG",
        _ => return,
    };
    // A panic must not unwind into C; there is nothing to report it to.
    let _ = std::panic::catch_unwind(|| emit(tag, &text));
}
