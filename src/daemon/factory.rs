//! Dictation backend construction: `[general] backend` through the shared
//! factory in [`whisrs::transcription::factory`], which recordings also use.

use std::sync::Arc;

use whisrs::transcription::factory::{
    canonical_backend_name, create_backend_named, local_transcribe_backend, model_for_backend,
};
use whisrs::transcription::TranscriptionBackend;
use whisrs::Config;

pub(crate) use whisrs::transcription::factory::resolve_tts_api_key;

/// The dictation backend: the one `[general] backend` names.
///
/// `local-transcribe` is warmed here: its engine starts and loads the model
/// in the background, so the first dictation does not wait for it. A
/// recording on another backend builds its own, which starts on first use.
pub(crate) fn create_backend(config: &Config) -> Arc<dyn TranscriptionBackend> {
    let name = config.general.backend.as_str();
    if canonical_backend_name(name) == "local-transcribe" {
        let backend = local_transcribe_backend(config);
        backend.warm();
        return Arc::new(backend);
    }
    create_backend_named(name, config)
}

/// The model dictation requests carry: `[general] backend`'s.
pub(crate) fn get_model_for_backend(config: &Config) -> String {
    model_for_backend(&config.general.backend, config)
}
