//! What a row offers: the values of its picker and of its `h`/`l` steps,
//! each with what it is, what applies while it is unset, and why a value
//! cannot be picked here. Built from the schema, the form as edited (the
//! TTS voices follow `[tts] backend`, and on OpenRouter its model) and the
//! lists the workers found.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use toml::Value;
use whisrs::config::catalog;
use whisrs::Config;

use super::form::Form;
use super::schema::{self, Field, Kind, ListKind, Opt, Source};
use super::Env;

/// A sound server input, as the worker found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The name `[audio] device` takes.
    pub id: String,
    pub description: String,
    /// What an output plays, not a microphone.
    pub monitor: bool,
}

/// A model file in the models folder: whisper's or a `.gguf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    pub path: PathBuf,
    pub size: u64,
}

/// A list a worker fills.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Listed<T> {
    #[default]
    NotAsked,
    Looking,
    Ready(Vec<T>),
    /// It could not be listed, and why.
    Failed(String),
}

/// The lists the workers found so far, and the harnesses found on `PATH`
/// when an agent's form opened (`None` before one did).
#[derive(Debug, Clone, Default)]
pub struct Lists {
    pub devices: Listed<Device>,
    pub models: Listed<ModelFile>,
    /// The models the LLM server at `llm_url` reports.
    pub llm_models: Listed<String>,
    pub llm_url: String,
    pub on_path: Option<BTreeSet<&'static str>>,
}

/// A worker's answer: a list, or why it could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    Devices(Result<Vec<Device>, String>),
    Models(Result<Vec<ModelFile>, String>),
    /// The models the LLM server at this URL reports; none when it cannot
    /// be asked, so its picker falls back to the catalog without a word.
    LlmModels(String, Vec<String>),
}

impl Lists {
    /// Whether to ask the worker for `kind`: not while it is on its way.
    /// A list not had yet shows as looked for; one had stays shown while
    /// it is asked again.
    pub fn ask(&mut self, kind: &ListKind) -> bool {
        fn mark<T>(listed: &mut Listed<T>) -> bool {
            match listed {
                Listed::Looking => false,
                Listed::Ready(_) => true,
                Listed::NotAsked | Listed::Failed(_) => {
                    *listed = Listed::Looking;
                    true
                }
            }
        }
        match kind {
            ListKind::Devices => mark(&mut self.devices),
            ListKind::Models => mark(&mut self.models),
            ListKind::LlmModels(url) => {
                if self.llm_url != *url {
                    self.llm_url = url.clone();
                    self.llm_models = Listed::NotAsked;
                }
                mark(&mut self.llm_models)
            }
        }
    }

    /// Whether `kind` is here.
    pub fn ready(&self, kind: &ListKind) -> bool {
        match kind {
            ListKind::Devices => matches!(self.devices, Listed::Ready(_)),
            ListKind::Models => matches!(self.models, Listed::Ready(_)),
            ListKind::LlmModels(url) => {
                self.llm_url == *url && matches!(self.llm_models, Listed::Ready(_))
            }
        }
    }

    /// Whether `kind` was never asked for.
    pub fn not_asked(&self, kind: &ListKind) -> bool {
        match kind {
            ListKind::Devices => matches!(self.devices, Listed::NotAsked),
            ListKind::Models => matches!(self.models, Listed::NotAsked),
            ListKind::LlmModels(url) => {
                self.llm_url != *url || matches!(self.llm_models, Listed::NotAsked)
            }
        }
    }

    /// The models the LLM server at `url` reported: kept unless these
    /// lists wait for another server's.
    pub fn llm_listed(&mut self, url: String, models: Vec<String>) {
        if self.llm_url != url && matches!(self.llm_models, Listed::Looking) {
            return;
        }
        self.llm_url = url;
        self.llm_models = Listed::Ready(models);
    }
}

/// One value a row offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// What is stored.
    pub value: String,
    /// What the picker shows for it: the value, or a file's name.
    pub label: String,
    pub about: String,
    /// Shown beside it, and it can still be picked (`not on PATH`).
    pub note: Option<String>,
    /// It cannot be picked here: why, short for the list and in full.
    pub refused: Option<(String, String)>,
}

impl Pick {
    fn of((value, about): Opt) -> Pick {
        Pick {
            value: value.to_string(),
            label: value.to_string(),
            about: about.to_string(),
            note: None,
            refused: None,
        }
    }
}

/// Whether a worker's list is still to come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loading {
    Done,
    Looking,
    /// It failed, and why; typing still works.
    Failed(String),
}

/// What a row offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub picks: Vec<Pick>,
    /// The unset row, saying what then applies; `None` when the key cannot
    /// be unset.
    pub unset: Option<String>,
    /// A typed value that is not listed can be used.
    pub open: bool,
    pub loading: Loading,
}

impl Options {
    fn closed(picks: Vec<Pick>, unset: Option<String>) -> Options {
        Options {
            picks,
            unset,
            open: false,
            loading: Loading::Done,
        }
    }

    /// The values `h`/`l` step through: unset first when it can be, then
    /// every value that can be picked.
    pub fn ring(&self) -> Vec<Option<String>> {
        let unset = self.unset.as_ref().map(|_| None);
        unset
            .into_iter()
            .chain(
                self.picks
                    .iter()
                    .filter(|p| p.refused.is_none())
                    .map(|p| Some(p.value.clone())),
            )
            .collect()
    }

    /// The pick for `value`, if listed.
    pub fn find(&self, value: &str) -> Option<&Pick> {
        self.picks.iter().find(|p| p.value == value)
    }
}

/// What `field` at `path` offers, in the form as edited.
pub fn options(field: &Field, path: &str, form: &Form, lists: &Lists) -> Options {
    let config = form.config();
    match &field.kind {
        Kind::Choice(choices) => Options::closed(choice_picks(path, choices, form, lists), None),
        Kind::MaybeChoice { unset, choices } => {
            let mut picks = choice_picks(path, choices, form, lists);
            if path == "recording.backend" {
                picks.extend(catalog::LIVE_ONLY_BACKENDS.iter().map(|&opt| {
                    let mut pick = Pick::of(opt);
                    pick.refused = Some((
                        "not file-capable".to_string(),
                        whisrs::transcription::live_only_error(opt.0).to_string(),
                    ));
                    pick
                }));
            }
            Options::closed(picks, Some(unset_text(path, unset, config)))
        }
        Kind::MaybeBool { unset } => Options::closed(
            vec![Pick::of(("true", "on")), Pick::of(("false", "off"))]
                .into_iter()
                .map(|mut pick| {
                    pick.label = pick.about.clone();
                    pick.about = String::new();
                    pick
                })
                .collect(),
            Some(unset.to_string()),
        ),
        Kind::Suggest { unset, from, .. } => {
            let (picks, loading) = source_picks(*from, config, lists);
            Options {
                picks,
                unset: unset.map(|unset| unset_text(path, unset, config)),
                open: true,
                loading,
            }
        }
        Kind::Path {
            unset,
            from: Some(from),
            ..
        } => {
            let (picks, loading) = source_picks(*from, config, lists);
            Options {
                picks,
                unset: unset.map(|unset| unset_text(path, unset, config)),
                open: true,
                loading,
            }
        }
        Kind::List {
            items: Some((from, _)),
            ..
        } => {
            let (picks, loading) = source_picks(*from, config, lists);
            Options {
                picks,
                unset: None,
                open: true,
                loading,
            }
        }
        _ => Options::closed(Vec::new(), None),
    }
}

/// The key names a hotkey can end in, each with a word on the ones that
/// can be bound alone.
pub fn hotkey_keys() -> Options {
    let picks = whisrs::hotkey::KEY_NAMES
        .iter()
        .map(|name| {
            let alone = whisrs::hotkey::parse_hotkey(name).is_ok();
            let modified = whisrs::hotkey::parse_hotkey(&format!("Super+{name}")).is_ok();
            let about = match (alone, modified) {
                (true, true) => "can be bound alone",
                (true, false) => match *name {
                    "MouseSide" => "back thumb button, bound alone only",
                    "MouseExtra" => "forward thumb button, bound alone only",
                    "MouseForward" | "MouseBack" => "few mice send it, bound alone only",
                    _ => "bound alone only",
                },
                _ => "",
            };
            Pick::of((name, about))
        })
        .collect();
    Options::closed(picks, None)
}

/// A closed list's picks, with what this build or this machine says
/// about each.
fn choice_picks(path: &str, choices: &[Opt], form: &Form, lists: &Lists) -> Vec<Pick> {
    choices
        .iter()
        .map(|&opt| {
            let mut pick = Pick::of(opt);
            if matches!(path, "general.backend" | "recording.backend") {
                pick.refused =
                    schema::backend_refusal(opt.0).map(|(short, why)| (short.to_string(), why));
            }
            if path.starts_with("agents.") && path.ends_with(".harness") {
                pick.note = harness_note(path, opt.0, form, lists);
            }
            if path == "local-transcribe.device" && opt.0 == "gpu" && !schema::GPU_BUILD {
                pick.refused = Some((
                    "no GPU build".to_string(),
                    "this whisrs was built without a GPU backend (vulkan, cuda or hipblas), so \
                     the model cannot load on a GPU: pick auto or cpu"
                        .to_string(),
                ));
            }
            pick
        })
        .collect()
}

/// `not on PATH` for a harness whose binary was not found there when the
/// form opened, unless the entry names its own `command`.
fn harness_note(path: &str, harness: &str, form: &Form, lists: &Lists) -> Option<String> {
    let found = lists.on_path.as_ref()?;
    let entry = path.trim_end_matches(".harness");
    let own = form
        .value(&format!("{entry}.command"))
        .and_then(Value::as_str)
        .is_some_and(|c| !c.trim().is_empty());
    let binary = whisrs::agent::Harness::parse(harness)?.default_command();
    (!own && !found.contains(binary)).then(|| "not on PATH".to_string())
}

/// The harness binaries `env`'s `PATH` has.
pub fn harnesses_on_path(env: &Env) -> BTreeSet<&'static str> {
    whisrs::agent::Harness::ALL
        .iter()
        .map(|harness| harness.default_command())
        .filter(|binary| super::find_on_path(env, binary).is_some())
        .collect()
}

/// What applies while `path` is unset: its `unset` words, with the value
/// they come to (`[general] language (en)`).
pub fn unset_text(path: &str, unset: &str, config: &Config) -> String {
    let (tts_backend, tts_url, tts_model) = tts_of(config);
    let recording = config.recording.clone().unwrap_or_default();
    let value = match path {
        "tts.model" => whisrs::tts::default_model(tts_backend, tts_url).map(str::to_string),
        "tts.voice" => match whisrs::tts::default_voice(tts_backend, tts_url, tts_model) {
            Some(voice) => Some(voice.to_string()),
            None => return "not used: the voice is in the model".to_string(),
        },
        "tts.url" => Some(whisrs::tts::DEFAULT_SIDECAR_URL.to_string()),
        "asr-sidecar.model" => Some(whisrs::transcription::factory::model_for_backend(
            "asr-sidecar",
            config,
        )),
        "recording.backend" => Some(config.general.backend.clone()),
        "recording.language" => Some(config.general.language.clone()),
        "recording.mic_language" | "recording.system_language" => Some(
            recording
                .language
                .clone()
                .unwrap_or_else(|| config.general.language.clone()),
        ),
        "recording.mic_device" => Some(config.audio.device.clone()),
        "local-transcribe.model" => {
            whisrs::default_transcribe_model(&config.general.language).map(|m| m.id.to_string())
        }
        _ => None,
    };
    match value {
        Some(value) => format!("{unset} ({value})"),
        None => unset.to_string(),
    }
}

/// `[tts]` backend, url and model, as the TTS lists read them.
fn tts_of(config: &Config) -> (&str, Option<&str>, Option<&str>) {
    let tts = config.tts.as_ref();
    (
        tts.map_or("groq", |t| t.backend.as_str()),
        tts.and_then(|t| t.url.as_deref()),
        tts.and_then(|t| t.model.as_deref()),
    )
}

/// A source's picks, and whether its list is still coming.
fn source_picks(from: Source, config: &Config, lists: &Lists) -> (Vec<Pick>, Loading) {
    let list = |opts: &[Opt]| opts.iter().copied().map(Pick::of).collect::<Vec<_>>();
    let (tts_backend, tts_url, tts_model) = tts_of(config);
    match from {
        Source::List(opts) => (list(opts), Loading::Done),
        Source::Languages { auto } => {
            let mut picks = Vec::new();
            if auto {
                picks.push(Pick::of(catalog::AUTO_LANGUAGE));
            }
            picks.extend(list(catalog::LANGUAGES));
            (picks, Loading::Done)
        }
        Source::TtsModels => (
            list(catalog::tts_models(tts_backend, tts_url)),
            Loading::Done,
        ),
        Source::TtsVoices => (
            list(catalog::tts_voices(tts_backend, tts_url, tts_model)),
            Loading::Done,
        ),
        Source::AsrSidecarModels => {
            let models = config
                .asr_sidecar
                .as_ref()
                .map_or(&[][..], |s| catalog::asr_sidecar_models(&s.url));
            (list(models), Loading::Done)
        }
        Source::LlmModels => {
            let url = config
                .llm
                .as_ref()
                .map(|l| l.api_url.clone())
                .unwrap_or_else(|| whisrs::llm::LlmConfig::default().api_url);
            let known = list(catalog::llm_models(&url));
            // A server on this machine: the models it reports, else (while
            // they come, or when it cannot say) the catalog's, quietly.
            let asked = matches!(
                from.list(config),
                Some(ListKind::LlmModels(models_url)) if models_url == lists.llm_url
            );
            match &lists.llm_models {
                Listed::Ready(models) if asked && !models.is_empty() => (
                    models.iter().map(String::as_str).map(server_pick).collect(),
                    Loading::Done,
                ),
                Listed::Looking if asked => (known, Loading::Looking),
                _ => (known, Loading::Done),
            }
        }
        Source::Inputs => {
            let mut picks = vec![Pick::of(("default", "the system's default input"))];
            let loading = loading_of(&lists.devices);
            if let Listed::Ready(devices) = &lists.devices {
                // Microphones first, then what the outputs play.
                let (monitors, mics): (Vec<&Device>, Vec<&Device>) =
                    devices.iter().partition(|d| d.monitor);
                picks.extend(mics.into_iter().map(device_pick));
                picks.extend(monitors.into_iter().map(|d| {
                    let mut pick = device_pick(d);
                    pick.about = format!("{} (monitor)", pick.about);
                    pick
                }));
            }
            (picks, loading)
        }
        Source::Monitors => {
            let mut picks = vec![Pick::of(("none", "the mic only"))];
            let loading = loading_of(&lists.devices);
            if let Listed::Ready(devices) = &lists.devices {
                picks.extend(devices.iter().filter(|d| d.monitor).map(device_pick));
            }
            (picks, loading)
        }
        Source::ModelFiles => {
            let mut loading = loading_of(&lists.models);
            let picks: Vec<Pick> = match &lists.models {
                Listed::Ready(files) => files
                    .iter()
                    .filter(|f| file_name(f).starts_with("ggml-"))
                    .map(model_pick)
                    .collect(),
                _ => Vec::new(),
            };
            if picks.is_empty() && lists.ready(&ListKind::Models) {
                loading = Loading::Failed(
                    "no ggml-*.bin in the models folder: whisrs setup downloads one".to_string(),
                );
            }
            (picks, loading)
        }
        Source::TranscribeModels => {
            let files = match &lists.models {
                Listed::Ready(files) => files.as_slice(),
                _ => &[],
            };
            let language = config.general.language.trim();
            let auto = catalog::transcribe_language(language).is_none();
            let mut picks: Vec<Pick> = catalog::TRANSCRIBE_MODELS
                .iter()
                .map(|m| {
                    let languages = match m.languages {
                        [one] => one.to_string(),
                        all => format!("{} languages", all.len()),
                    };
                    let have = files.iter().any(|f| file_name(f) == m.file);
                    // What sets them apart first, a language it lacks
                    // before all: a long one is cut, a note after it too.
                    let lacks = if auto || m.lists_language(language) {
                        String::new()
                    } else {
                        format!("does not take {language}, ")
                    };
                    Pick {
                        value: m.id.to_string(),
                        label: m.id.to_string(),
                        about: format!(
                            "{lacks}{}{}, {languages}, {}, {}, {}",
                            size(m.bytes),
                            if have { ", downloaded" } else { "" },
                            if m.vocabulary {
                                "vocabulary"
                            } else {
                                "no vocabulary"
                            },
                            m.license,
                            m.label,
                        ),
                        note: None,
                        refused: None,
                    }
                })
                .collect();
            // The other .gguf files: a catalog model's is listed by its id.
            picks.extend(
                files
                    .iter()
                    .filter(|f| {
                        let name = file_name(f);
                        name.ends_with(".gguf")
                            && !catalog::TRANSCRIBE_MODELS.iter().any(|m| m.file == name)
                    })
                    .map(model_pick),
            );
            (picks, loading_of(&lists.models))
        }
    }
}

/// A model file's name.
fn file_name(file: &ModelFile) -> String {
    file.path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn loading_of<T>(listed: &Listed<T>) -> Loading {
    match listed {
        Listed::NotAsked | Listed::Ready(_) => Loading::Done,
        Listed::Looking => Loading::Looking,
        Listed::Failed(why) => Loading::Failed(why.clone()),
    }
}

/// A model an LLM server reported.
fn server_pick(id: &str) -> Pick {
    Pick {
        value: id.to_string(),
        label: id.to_string(),
        about: "on this server".to_string(),
        note: None,
        refused: None,
    }
}

fn device_pick(device: &Device) -> Pick {
    Pick {
        value: device.id.clone(),
        label: device.id.clone(),
        about: device.description.clone(),
        note: None,
        refused: None,
    }
}

fn model_pick(file: &ModelFile) -> Pick {
    Pick {
        value: file.path.to_string_lossy().into_owned(),
        label: file_name(file),
        about: size(file.size),
        note: None,
        refused: None,
    }
}

/// A file size as people read it: `142 MB`, `1.6 GB`.
pub fn size(bytes: u64) -> String {
    const MB: f64 = 1_000_000.0;
    let mb = bytes as f64 / MB;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else if mb >= 1.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{:.0} kB", bytes as f64 / 1000.0)
    }
}

/// The model files in `dir`, whisper's `ggml-*.bin` and `.gguf` ones, by
/// name; `home` shortens the folder to `~` in what it says.
pub fn model_files(dir: &Path, home: Option<&str>) -> Result<Vec<ModelFile>, String> {
    let shown = super::tilde(dir, home);
    let entries = std::fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!(
            "no models in {} yet: whisrs setup downloads one",
            shown.display()
        ),
        _ => format!("cannot read {}: {e}", shown.display()),
    })?;
    let mut files: Vec<ModelFile> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            (name.starts_with("ggml-") && name.ends_with(".bin")) || name.ends_with(".gguf")
        })
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file().then(|| ModelFile {
                path: entry.path(),
                size: meta.len(),
            })
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.is_empty() {
        return Err(format!(
            "no models in {}: whisrs setup downloads one",
            shown.display()
        ));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(toml: &str) -> Form {
        Form::new(toml::from_str(toml).unwrap()).unwrap()
    }

    fn field(path: &str) -> &'static Field {
        schema::SECTIONS
            .iter()
            .flat_map(|s| match s.body {
                schema::Body::Rows(fields) => fields.iter(),
                schema::Body::Entries(e) => e.fields.iter(),
                schema::Body::Map(_) => [].iter(),
            })
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("no row {path}"))
    }

    fn values(options: &Options) -> Vec<&str> {
        options.picks.iter().map(|p| p.value.as_str()).collect()
    }

    /// The TTS lists follow the backend as edited.
    #[test]
    fn tts_models_and_voices_follow_the_backend() {
        let lists = Lists::default();
        let groq = form("");
        let model = options(field("tts.model"), "tts.model", &groq, &lists);
        assert_eq!(values(&model)[0], "canopylabs/orpheus-v1-english");
        assert_eq!(
            model.unset.as_deref(),
            Some("backend default (canopylabs/orpheus-v1-english)")
        );
        let openai = form("[tts]\nbackend = \"openai\"\n");
        let voice = options(field("tts.voice"), "tts.voice", &openai, &lists);
        assert!(values(&voice).contains(&"marin"));
        assert_eq!(voice.unset.as_deref(), Some("backend default (alloy)"));
        let deepgram = form("[tts]\nbackend = \"deepgram\"\n");
        let voice = options(field("tts.voice"), "tts.voice", &deepgram, &lists);
        assert!(voice.picks.is_empty());
        assert_eq!(
            voice.unset.as_deref(),
            Some("not used: the voice is in the model")
        );

        // tts-sidecar: Kokoro on a server of your own, OpenRouter's models
        // on its URL, each with its own voices.
        let own = form("[tts]\nbackend = \"tts-sidecar\"\n");
        let model = options(field("tts.model"), "tts.model", &own, &lists);
        assert_eq!(values(&model), ["kokoro"]);
        let openrouter = "[tts]\nbackend = \"tts-sidecar\"\n\
                          url = \"https://openrouter.ai/api/v1/audio/speech\"\n";
        let model = options(field("tts.model"), "tts.model", &form(openrouter), &lists);
        assert_eq!(values(&model)[0], "hexgrad/kokoro-82m");
        assert!(values(&model).contains(&"heygen/heygen-voice-1-turbo:free"));
        assert_eq!(
            model.unset.as_deref(),
            Some("backend default (hexgrad/kokoro-82m)")
        );
        let voice = options(field("tts.voice"), "tts.voice", &form(openrouter), &lists);
        assert_eq!(voice.picks.len(), catalog::KOKORO_VOICES.len());
        assert_eq!(voice.unset.as_deref(), Some("backend default (af_heart)"));
        let eleven = form(&format!(
            "{openrouter}model = \"elevenlabs/eleven-flash-v2.5\"\n"
        ));
        let voice = options(field("tts.voice"), "tts.voice", &eleven, &lists);
        assert!(values(&voice).contains(&"george"));
        assert!(!values(&voice).contains(&"af_heart"));
        // The voice the daemon sends for that model while it is unset.
        assert_eq!(voice.unset.as_deref(), Some("backend default (adam)"));
        assert!(voice.open);
        let voxtral = form(&format!(
            "{openrouter}model = \"mistralai/voxtral-mini-tts-3-0\"\n"
        ));
        let voice = options(field("tts.voice"), "tts.voice", &voxtral, &lists);
        assert_eq!(
            voice.unset.as_deref(),
            Some("backend default (en_paul_neutral)")
        );
        // Off OpenRouter the model does not change it.
        let own_voxtral =
            form("[tts]\nbackend = \"tts-sidecar\"\nmodel = \"mistralai/voxtral-mini-tts-3-0\"\n");
        let voice = options(field("tts.voice"), "tts.voice", &own_voxtral, &lists);
        assert_eq!(voice.unset.as_deref(), Some("backend default (af_heart)"));
    }

    /// The sidecar URLs offer a server of your own and OpenRouter, and the
    /// models follow the URL's host: OpenRouter's, else none to pick (any
    /// name is typed).
    #[test]
    fn sidecar_urls_and_models_follow_the_host() {
        let lists = Lists::default();
        let own = form("[general]\nbackend = \"asr-sidecar\"\n[asr-sidecar]\n");
        let url = options(field("asr-sidecar.url"), "asr-sidecar.url", &own, &lists);
        assert_eq!(
            values(&url),
            [
                "http://127.0.0.1:8765/transcribe",
                catalog::OPENROUTER_STT_URL
            ]
        );
        assert!(url.open && url.unset.is_none());
        let models = options(
            field("asr-sidecar.model"),
            "asr-sidecar.model",
            &own,
            &lists,
        );
        assert!(models.picks.is_empty() && models.open);

        let openrouter = form(
            "[general]\nbackend = \"asr-sidecar\"\n\
             [asr-sidecar]\nurl = \"https://openrouter.ai/api/v1/audio/transcriptions\"\n",
        );
        let models = options(
            field("asr-sidecar.model"),
            "asr-sidecar.model",
            &openrouter,
            &lists,
        );
        assert_eq!(values(&models)[0], "openai/whisper-large-v3-turbo");
        assert_eq!(models.picks.len(), catalog::OPENROUTER_STT_MODELS.len());
        assert_eq!(
            models.picks[0].about,
            "Whisper Large V3 Turbo, $0.012 per hour"
        );

        // [tts] url: unset is the local default, which is listed too.
        let url = options(field("tts.url"), "tts.url", &form(""), &lists);
        assert_eq!(
            values(&url),
            [
                whisrs::tts::DEFAULT_SIDECAR_URL,
                catalog::OPENROUTER_TTS_URL
            ]
        );
        assert_eq!(
            url.unset.as_deref(),
            Some("not set (http://127.0.0.1:8880/v1/audio/speech)")
        );
    }

    /// The chat models follow `[llm] api_url`: the catalog's for a host it
    /// knows; for a server on this machine, the ones it reports, else
    /// (while they come, or when it cannot say) the catalog's: Ollama's, or
    /// none, and any name is typed.
    #[test]
    fn llm_models_follow_the_url_host() {
        const LLAMA: &str = "http://127.0.0.1:8080/v1/chat/completions";
        const LLAMA_MODELS: &str = "http://127.0.0.1:8080/v1/models";
        const OLLAMA: &str = "http://localhost:11434/v1/chat/completions";
        const OLLAMA_MODELS: &str = "http://localhost:11434/v1/models";
        let served = |url: &str, models: Listed<String>| Lists {
            llm_url: url.to_string(),
            llm_models: models,
            ..Lists::default()
        };
        let ready = |ids: &[&str]| Listed::Ready(ids.iter().map(|id| id.to_string()).collect());
        for (name, api_url, lists, first, loading) in [
            (
                "groq",
                "https://api.groq.com/openai/v1/chat/completions",
                Lists::default(),
                Some("openai/gpt-oss-20b"),
                Loading::Done,
            ),
            (
                "a server elsewhere",
                "http://10.0.0.2:8000/v1/chat/completions",
                Lists::default(),
                None,
                Loading::Done,
            ),
            (
                "llama.cpp, not asked",
                LLAMA,
                Lists::default(),
                None,
                Loading::Done,
            ),
            (
                "llama.cpp, looking",
                LLAMA,
                served(LLAMA_MODELS, Listed::Looking),
                None,
                Loading::Looking,
            ),
            (
                "llama.cpp, listed",
                LLAMA,
                served(LLAMA_MODELS, ready(&["cleanup-1"])),
                Some("cleanup-1"),
                Loading::Done,
            ),
            (
                "llama.cpp, down",
                LLAMA,
                served(LLAMA_MODELS, ready(&[])),
                None,
                Loading::Done,
            ),
            (
                "another server's list",
                LLAMA,
                served(OLLAMA_MODELS, ready(&["qwen3:4b"])),
                None,
                Loading::Done,
            ),
            (
                "Ollama, looking",
                OLLAMA,
                served(OLLAMA_MODELS, Listed::Looking),
                Some("llama3.2"),
                Loading::Looking,
            ),
            (
                "Ollama, listed",
                OLLAMA,
                served(OLLAMA_MODELS, ready(&["qwen3:4b"])),
                Some("qwen3:4b"),
                Loading::Done,
            ),
            (
                "Ollama, down",
                OLLAMA,
                served(OLLAMA_MODELS, ready(&[])),
                Some("llama3.2"),
                Loading::Done,
            ),
        ] {
            let form = form(&format!("[llm]\napi_url = \"{api_url}\"\n"));
            let models = options(field("llm.model"), "llm.model", &form, &lists);
            assert_eq!(values(&models).first().copied(), first, "{name}");
            assert_eq!(models.loading, loading, "{name}");
            assert!(models.open, "{name}");
        }
    }

    /// The unset row names what then applies.
    #[test]
    fn unset_says_what_applies() {
        let lists = Lists::default();
        let f = form("[general]\nlanguage = \"de\"\n[recording]\nlanguage = \"fr\"\n");
        let language = options(
            field("recording.language"),
            "recording.language",
            &f,
            &lists,
        );
        assert_eq!(language.unset.as_deref(), Some("[general] language (de)"));
        let mic = options(
            field("recording.mic_language"),
            "recording.mic_language",
            &f,
            &lists,
        );
        assert_eq!(mic.unset.as_deref(), Some("as language (fr)"));
        let backend = options(field("recording.backend"), "recording.backend", &f, &lists);
        assert_eq!(backend.unset.as_deref(), Some("same as dictation (groq)"));
        // The realtime backends are there, and refused with the reason.
        let realtime = backend.find("openai-realtime").unwrap();
        let (short, why) = realtime.refused.clone().unwrap();
        assert_eq!(short, "not file-capable");
        assert!(why.contains("only transcribes live audio"), "{why}");
        assert!(!backend.ring().contains(&Some("openai-realtime".into())));
    }

    /// Microphones, then monitors, marked; the system device lists only
    /// monitors.
    #[test]
    fn devices_list_microphones_then_monitors() {
        let lists = Lists {
            devices: Listed::Ready(vec![
                Device {
                    id: "alsa_output.speaker.monitor".into(),
                    description: "Monitor of Speaker".into(),
                    monitor: true,
                },
                Device {
                    id: "alsa_input.usb-yeti".into(),
                    description: "Blue Yeti".into(),
                    monitor: false,
                },
            ]),
            ..Lists::default()
        };
        let f = form("");
        let inputs = options(field("audio.device"), "audio.device", &f, &lists);
        assert_eq!(
            values(&inputs),
            [
                "default",
                "alsa_input.usb-yeti",
                "alsa_output.speaker.monitor"
            ]
        );
        assert_eq!(inputs.picks[2].about, "Monitor of Speaker (monitor)");
        let system = options(
            field("recording.system_device"),
            "recording.system_device",
            &f,
            &lists,
        );
        assert_eq!(values(&system), ["none", "alsa_output.speaker.monitor"]);

        let looking = Lists {
            devices: Listed::Looking,
            ..Lists::default()
        };
        let inputs = options(field("audio.device"), "audio.device", &f, &looking);
        assert_eq!(inputs.loading, Loading::Looking);
        assert_eq!(values(&inputs), ["default"]);
    }

    #[test]
    fn a_harness_not_on_path_is_noted_unless_the_entry_names_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Env::from_pairs(&[("PATH", dir.path().to_str().unwrap())]);
        let f = form("[[agents]]\nname = \"j\"\n");
        // Not looked up yet: nothing is said.
        let unknown = options(field("harness"), "agents.0.harness", &f, &Lists::default());
        assert_eq!(unknown.find("claude").unwrap().note, None);
        let lists = Lists {
            on_path: Some(harnesses_on_path(&env)),
            ..Lists::default()
        };
        assert_eq!(lists.on_path.as_ref().unwrap().len(), 1);
        let harness = options(field("harness"), "agents.0.harness", &f, &lists);
        assert_eq!(
            harness.find("claude").unwrap().note.as_deref(),
            Some("not on PATH")
        );
        assert_eq!(harness.find("codex").unwrap().note, None);
        let own = form("[[agents]]\nname = \"j\"\ncommand = \"/opt/claude\"\n");
        let harness = options(field("harness"), "agents.0.harness", &own, &lists);
        assert_eq!(harness.find("claude").unwrap().note, None);
    }

    /// The models folder lists whisper's `ggml-*.bin` and the `.gguf`
    /// files. Whisper's row offers its own; local-transcribe's the catalog,
    /// each marked when downloaded or when it does not take the language,
    /// then the other `.gguf` files, and unset says which model the
    /// language picks.
    #[test]
    fn model_files_are_offered_to_their_backend() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ggml-small.en.bin"), vec![0u8; 2_000_000]).unwrap();
        for name in [
            "ggml-base.en.bin",
            "ggml-base.en.bin.part",
            "cohere-transcribe-2.0-nano-Q8_0.gguf",
            "own.gguf",
            "own.gguf.1-2.part",
            "notes.txt",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let files = model_files(dir.path(), None).unwrap();
        let names: Vec<String> = files.iter().map(file_name).collect();
        assert_eq!(
            names,
            [
                "cohere-transcribe-2.0-nano-Q8_0.gguf",
                "ggml-base.en.bin",
                "ggml-small.en.bin",
                "own.gguf"
            ]
        );
        assert_eq!(size(files[2].size), "2 MB");
        assert!(model_files(&dir.path().join("none"), None)
            .unwrap_err()
            .contains("whisrs setup downloads one"));

        let lists = Lists {
            models: Listed::Ready(files.clone()),
            ..Lists::default()
        };
        let de = form("[general]\nlanguage = \"de\"\n");
        let row = |path: &str, f: &Form, lists: &Lists| options(field(path), path, f, lists);
        let whisper = row("local-whisper.model_path", &de, &lists);
        let labels: Vec<&str> = whisper.picks.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["ggml-base.en.bin", "ggml-small.en.bin"]);
        let transcribe = row("local-transcribe.model", &de, &lists);
        let own = dir.path().join("own.gguf").display().to_string();
        assert_eq!(
            values(&transcribe),
            [
                "parakeet-unified-en",
                "cohere-2-nano",
                "parakeet-v3",
                "cohere-2",
                own.as_str()
            ]
        );
        let pick = |id: &str| transcribe.find(id).unwrap().clone();
        assert_eq!(
            pick("cohere-2-nano").about,
            "528 MB, downloaded, 14 languages, no vocabulary, Apache-2.0, Cohere Transcribe 2 \
             Nano"
        );
        assert_eq!(
            pick("parakeet-unified-en").about,
            "does not take de, 731 MB, en, vocabulary, NVIDIA Open Model License, Parakeet \
             Unified (English)"
        );
        assert!(pick("parakeet-v3")
            .about
            .starts_with("740 MB, 25 languages"));
        assert_eq!(
            transcribe.unset.as_deref(),
            Some("by language (cohere-2-nano)")
        );
        assert!(transcribe.open);

        // A folder of .gguf files only has no whisper model to offer.
        let gguf_only = Lists {
            models: Listed::Ready(vec![files[3].clone()]),
            ..Lists::default()
        };
        let whisper = row("local-whisper.model_path", &de, &gguf_only);
        assert!(whisper.picks.is_empty());
        assert!(
            matches!(whisper.loading, Loading::Failed(why) if why.starts_with("no ggml-*.bin"))
        );

        // gpu is refused in a build without a GPU backend.
        let device = row("local-transcribe.device", &de, &lists);
        assert_eq!(
            device.find("gpu").unwrap().refused.is_some(),
            !schema::GPU_BUILD
        );
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(size(142_000_000), "142 MB");
        assert_eq!(size(1_620_000_000), "1.6 GB");
        assert_eq!(size(900), "1 kB");
    }

    /// Every key a hotkey picker offers parses as a hotkey's key, with a
    /// modifier or, for a mouse button, alone.
    #[test]
    fn hotkey_keys_all_parse() {
        let keys = hotkey_keys();
        for pick in &keys.picks {
            let alone = whisrs::hotkey::parse_hotkey(&pick.value);
            let modified = whisrs::hotkey::parse_hotkey(&format!("Super+{}", pick.value));
            if pick.about.ends_with("bound alone only") {
                assert!(alone.is_ok() && modified.is_err(), "{}", pick.value);
            } else {
                assert!(modified.is_ok(), "{}", pick.value);
            }
        }
        assert_eq!(keys.find("F13").unwrap().about, "can be bound alone");
        assert_eq!(keys.find("D").unwrap().about, "");
    }
}
