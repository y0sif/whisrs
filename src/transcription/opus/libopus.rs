//! The libopus calls the encoder makes, from `unsafe-libopus`, with the C
//! names and signatures, so [`super`] is written once against them.
//! `opus_encoder_ctl` is variadic in C and a macro in `unsafe-libopus`, so
//! it is wrapped as [`encoder_set`] and [`encoder_get`] for the
//! one-`opus_int32` requests.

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

pub(super) use bundled::*;
