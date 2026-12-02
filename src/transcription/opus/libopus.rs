//! The libopus calls the encoder makes, from whichever libopus the build
//! has: the system's shared library (feature `opus-system`, linked by
//! `build.rs` through pkg-config) or `unsafe-libopus` (feature `opus`).
//! When both features are on, the system library wins.
//!
//! Each half exposes the same names with the C signatures, so
//! [`super`] is written once against them. `opus_encoder_ctl` is variadic in
//! C and a macro in `unsafe-libopus`, so both halves wrap it as
//! [`encoder_set`] and [`encoder_get`] for the one-`opus_int32` requests.

#[cfg(feature = "opus-system")]
mod system {
    use std::ffi::{c_char, c_int};

    /// An `OpusEncoder`, opaque.
    #[repr(C)]
    pub struct OpusEncoder {
        _private: [u8; 0],
    }

    /// An `OpusDecoder`, opaque.
    #[cfg(test)]
    #[repr(C)]
    pub struct OpusDecoder {
        _private: [u8; 0],
    }

    // The values from <opus/opus_defines.h>, part of the stable ABI.
    pub const OPUS_OK: i32 = 0;
    pub const OPUS_APPLICATION_VOIP: i32 = 2048;
    pub const OPUS_SET_BITRATE_REQUEST: i32 = 4002;
    pub const OPUS_SET_COMPLEXITY_REQUEST: i32 = 4010;
    pub const OPUS_SET_SIGNAL_REQUEST: i32 = 4024;
    pub const OPUS_GET_LOOKAHEAD_REQUEST: i32 = 4027;
    pub const OPUS_SIGNAL_VOICE: i32 = 3001;

    extern "C" {
        pub fn opus_encoder_create(
            fs: i32,
            channels: c_int,
            application: c_int,
            error: *mut c_int,
        ) -> *mut OpusEncoder;
        pub fn opus_encode(
            st: *mut OpusEncoder,
            pcm: *const i16,
            frame_size: c_int,
            data: *mut u8,
            max_data_bytes: i32,
        ) -> i32;
        pub fn opus_encoder_destroy(st: *mut OpusEncoder);
        fn opus_encoder_ctl(st: *mut OpusEncoder, request: c_int, ...) -> c_int;
        fn opus_get_version_string() -> *const c_char;

        #[cfg(test)]
        pub fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int)
            -> *mut OpusDecoder;
        #[cfg(test)]
        pub fn opus_decode(
            st: *mut OpusDecoder,
            data: *const u8,
            len: i32,
            pcm: *mut i16,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;
        #[cfg(test)]
        pub fn opus_decoder_destroy(st: *mut OpusDecoder);
    }

    /// `opus_encoder_ctl(st, request, value)` for a SET request that takes
    /// one `opus_int32`.
    ///
    /// # Safety
    ///
    /// `st` is a live encoder and `request` takes one `opus_int32`.
    pub unsafe fn encoder_set(st: *mut OpusEncoder, request: i32, value: i32) -> i32 {
        opus_encoder_ctl(st, request, value)
    }

    /// `opus_encoder_ctl(st, request, value)` for a GET request that writes
    /// one `opus_int32`.
    ///
    /// # Safety
    ///
    /// `st` is a live encoder and `request` writes one `opus_int32`.
    pub unsafe fn encoder_get(st: *mut OpusEncoder, request: i32, value: &mut i32) -> i32 {
        opus_encoder_ctl(st, request, value as *mut i32)
    }

    /// The library's version, e.g. `libopus 1.4`.
    pub fn version() -> String {
        // SAFETY: a static NUL-terminated string owned by libopus.
        unsafe { std::ffi::CStr::from_ptr(opus_get_version_string()) }
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(feature = "opus-system")]
pub(super) use system::*;

#[cfg(not(feature = "opus-system"))]
mod bundled {
    use unsafe_libopus::opus_encoder_ctl;
    #[cfg(test)]
    pub use unsafe_libopus::{opus_decode, opus_decoder_create, opus_decoder_destroy, OpusDecoder};
    pub use unsafe_libopus::{
        opus_encode, opus_encoder_create, opus_encoder_destroy, OpusEncoder, OPUS_APPLICATION_VOIP,
        OPUS_GET_LOOKAHEAD_REQUEST, OPUS_OK, OPUS_SET_BITRATE_REQUEST, OPUS_SET_COMPLEXITY_REQUEST,
        OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE,
    };

    /// `opus_encoder_ctl(st, request, value)` for a SET request that takes
    /// one `opus_int32`.
    ///
    /// # Safety
    ///
    /// `st` is a live encoder and `request` takes one `opus_int32`.
    pub unsafe fn encoder_set(st: *mut OpusEncoder, request: i32, value: i32) -> i32 {
        opus_encoder_ctl!(st, request, value)
    }

    /// `opus_encoder_ctl(st, request, value)` for a GET request that writes
    /// one `opus_int32`.
    ///
    /// # Safety
    ///
    /// `st` is a live encoder and `request` writes one `opus_int32`.
    pub unsafe fn encoder_get(st: *mut OpusEncoder, request: i32, value: &mut i32) -> i32 {
        opus_encoder_ctl!(st, request, value)
    }

    /// The library's version: `unsafe-libopus (rust port) 1.3.1`.
    pub fn version() -> String {
        unsafe_libopus::opus_get_version_string().to_string()
    }
}

#[cfg(not(feature = "opus-system"))]
pub(super) use bundled::*;
