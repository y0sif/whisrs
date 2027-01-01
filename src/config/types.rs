//! Configuration structs, defaults, and validation for `config.toml`.

use audio_silence_gate::Vad;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::config::catalog::{
    find_transcribe_model, transcribe_language, TranscribeModel, TRANSCRIBE_MODELS,
};
use crate::hotkey;
use crate::ipc::validate_language_override;
use crate::llm;
use crate::recording::TrackKind;
use crate::transcription::deepgram;
use crate::transcription::openai_realtime_protocol::{
    openai_model_supports_languages, openai_model_supports_prompt, OpenAiRealtimeProfile,
    TurnDetectionMode,
};
use crate::WhisrsError;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Top-level configuration deserialized from `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub input: InputConfig,
    #[serde(default)]
    pub deepgram: Option<DeepgramConfig>,
    #[serde(default)]
    pub groq: Option<GroqConfig>,
    #[serde(default)]
    pub openai: Option<OpenAiConfig>,
    #[serde(default, rename = "local-whisper", alias = "local")]
    pub local_whisper: Option<LocalWhisperConfig>,
    #[serde(default, rename = "local-vosk")]
    pub local_vosk: Option<LocalVoskConfig>,
    #[serde(default, rename = "local-parakeet")]
    pub local_parakeet: Option<LocalParakeetConfig>,
    #[serde(default, rename = "local-transcribe")]
    pub local_transcribe: Option<LocalTranscribeConfig>,
    #[serde(default, rename = "asr-sidecar", alias = "asr", alias = "vibevoice")]
    pub asr_sidecar: Option<AsrSidecarConfig>,
    #[serde(default, rename = "openai-compatible-realtime")]
    pub openai_compatible_realtime: Option<OpenAiCompatibleRealtimeConfig>,
    /// LLM configuration for command mode (text rewriting).
    #[serde(default)]
    pub llm: Option<llm::LlmConfig>,
    /// Text-to-speech configuration for read-selection-aloud.
    #[serde(default)]
    pub tts: Option<TtsConfig>,
    /// Global hotkey configuration.
    #[serde(default)]
    pub hotkeys: Option<HotkeyConfig>,
    /// Recording-lifecycle hooks: media pause + shell commands on record start/stop.
    #[serde(default)]
    pub hooks: Option<HooksConfig>,
    /// Overlay appearance config (theme, dimensions, optional custom colors).
    #[serde(default)]
    pub overlay: Option<OverlayConfig>,
    /// The agent overlay (`[agent_overlay]`): one row per active
    /// `[[agents]]` entry, apart from the recording pill.
    #[serde(default)]
    pub agent_overlay: Option<AgentOverlayConfig>,
    /// Named custom LLM commands, each with its own hotkey (see
    /// [`llm::LlmCommandConfig`]). Empty by default.
    #[serde(default)]
    pub llm_commands: Vec<llm::LlmCommandConfig>,
    /// Coding agents driven by voice (see [`crate::agent::AgentConfig`]).
    /// Empty by default: with none, agent mode writes nothing and runs
    /// only one `systemctl --user list-units` at startup (the scope sweep).
    /// Left out of the file when empty: an `agents = []` there would make a
    /// pasted `[[agents]]` block invalid TOML.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<crate::agent::AgentConfig>,
    /// Word/phrase replacements applied to every dictation before it is
    /// typed, and to every line of a recording's transcript:
    /// `"package build" = "PKGBUILD"`. Matching rules are in
    /// [`crate::replacements`]. Empty by default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub replacements: BTreeMap<String, String>,
    /// Exact systemd unit or OpenRC user service name for each profile or `base`.
    /// Only assignments in config.toml count, even on a profile switch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_services: BTreeMap<String, String>,
    /// The recording feature: record mic + system audio, then transcribe it.
    #[serde(default)]
    pub recording: Option<RecordingConfig>,
}

/// Recording feature configuration (`[recording]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordingConfig {
    /// Transcription backend for recordings. `None` uses `general.backend`.
    #[serde(default)]
    pub backend: Option<String>,
    /// Name used for the "me" speaker. `None` uses the passwd full name, else `$USER`.
    #[serde(default)]
    pub user_name: Option<String>,
    /// Language of both tracks. `None` uses `[general] language`.
    #[serde(default)]
    pub language: Option<String>,
    /// Language of the mic track. `None` uses `language`.
    #[serde(default)]
    pub mic_language: Option<String>,
    /// Language of the system track. `None` uses `language`.
    #[serde(default)]
    pub system_language: Option<String>,
    /// Microphone device. `None` uses `[audio] device`.
    #[serde(default)]
    pub mic_device: Option<String>,
    /// System audio source. `None`/`"default"` = default monitor, `"none"` = mic only.
    #[serde(default)]
    pub system_device: Option<String>,
    /// Recording stops automatically after this many minutes.
    #[serde(default = "default_recording_max_duration_minutes")]
    pub max_duration_minutes: u32,
    /// Days to keep audio of processed recordings (0 = delete right away, negative = keep forever).
    #[serde(default = "default_recording_audio_retention_days")]
    pub audio_retention_days: i64,
    /// Recordings directory. `None` = `$XDG_DATA_HOME/whisrs/recordings`.
    #[serde(default)]
    pub dir: Option<String>,
    /// How the voices on the system track are told apart.
    #[serde(default)]
    pub diarization: DiarizationMode,
    /// A diarization sidecar: `POST` a track's speech as a WAV, get each
    /// voice's turns back. Blank is unset.
    #[serde(default)]
    pub diarization_url: Option<String>,
    /// How many voices the diarization sidecar should find on the system
    /// track (on the mic of a recording without one). 0 lets it decide.
    #[serde(default)]
    pub num_speakers: u32,
    /// Several people share the mic (an in-person meeting): its voices are
    /// told apart too. `false` makes the whole mic track the user.
    #[serde(default)]
    pub shared_mic: bool,
    /// Ask the `[llm]` who the voices left unnamed are, from excerpts of the
    /// transcript ([`crate::recording::llm_names`]). Off by default: it
    /// sends the transcript's words to the LLM.
    #[serde(default)]
    pub name_speakers: bool,
    /// Summarize each transcript with the `[llm]` once it is written, and
    /// title a recording that has no title of the user's
    /// ([`crate::recording::summary`]). Off by default: it sends the whole
    /// transcript to the LLM. `whisrs recording summarize` works either way.
    #[serde(default)]
    pub summary: bool,
    /// What the summary should look like, in place of the default rules
    /// ([`crate::recording::summary::DEFAULT_RULES`]). Blank is unset.
    #[serde(default)]
    pub summary_instruction: Option<String>,
}

/// `[recording] diarization`: how the voices of a recording are told apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiarizationMode {
    /// `sidecar` when `diarization_url` is set, else `backend` on Deepgram,
    /// else `off`.
    #[default]
    Auto,
    /// The transcription backend labels speakers: Deepgram, or an
    /// `asr-sidecar` that returns `segments[].speaker`.
    Backend,
    /// The diarization sidecar at `diarization_url` finds the voices, and
    /// any backend transcribes the words.
    Sidecar,
    /// One speaker per track, as before speakers were separated.
    Off,
}

fn default_recording_max_duration_minutes() -> u32 {
    180
}

fn default_recording_audio_retention_days() -> i64 {
    7
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            backend: None,
            user_name: None,
            language: None,
            mic_language: None,
            system_language: None,
            mic_device: None,
            system_device: None,
            max_duration_minutes: default_recording_max_duration_minutes(),
            audio_retention_days: default_recording_audio_retention_days(),
            dir: None,
            diarization: DiarizationMode::default(),
            diarization_url: None,
            num_speakers: 0,
            shared_mic: false,
            name_speakers: false,
            summary: false,
            summary_instruction: None,
        }
    }
}

impl RecordingConfig {
    /// The effective recording config: `[recording]` if present, else defaults.
    pub fn effective(config: &Config) -> RecordingConfig {
        config.recording.clone().unwrap_or_default()
    }

    /// The rules a summary follows: `summary_instruction`, trimmed, else
    /// the default ones. Blank is unset.
    #[cfg(feature = "recording")]
    pub fn summary_rules(&self) -> &str {
        self.summary_instruction
            .as_deref()
            .map(str::trim)
            .filter(|i| !i.is_empty())
            .unwrap_or(crate::recording::summary::DEFAULT_RULES)
    }

    /// `diarization_url`, trimmed; blank is unset.
    pub fn diarization_url(&self) -> Option<&str> {
        self.diarization_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    }

    /// The language track `kind` of a recording is transcribed in when the
    /// recording does not set one (`-l`, `--mic-language`,
    /// `--system-language`): `mic_language` or `system_language`, else
    /// `language`, else `general_language` (`[general] language`). A value
    /// from this section is normalized like `-l`; blank counts as unset.
    pub fn language_for(&self, kind: TrackKind, general_language: &str) -> String {
        let own = match kind {
            TrackKind::Mic => self.mic_language.as_deref(),
            TrackKind::System => self.system_language.as_deref(),
        };
        [own, self.language.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| validate_language_override(l).unwrap_or_else(|_| l.to_string()))
            .unwrap_or_else(|| general_language.to_string())
    }
}

/// Global hotkey configuration — key combos that trigger actions.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HotkeyConfig {
    /// Hotkey to toggle dictation (e.g. "Super+Shift+D").
    pub toggle: Option<String>,
    /// Hotkey to cancel dictation (e.g. "Super+Shift+Escape").
    pub cancel: Option<String>,
    /// Hotkey to start command mode (e.g. "Super+Shift+C").
    pub command: Option<String>,
    /// Hotkey to read the selected text aloud (e.g. "Super+Shift+R").
    #[serde(alias = "read")]
    pub speak: Option<String>,
    /// Hotkey to start or stop a recording of mic + system audio (e.g. "Super+Shift+M").
    pub recording: Option<String>,
    /// Hotkey to switch to the next config profile: base, then the
    /// profiles by name, wrapping (e.g. "Super+Shift+P").
    pub next_profile: Option<String>,
    /// Push-to-talk: dictation records while this is held and is
    /// transcribed on release (e.g. "ScrollLock").
    pub hold: Option<String>,
}

/// Recording-lifecycle hooks. `media_auto_pause` pauses the MPRIS players
/// that are currently playing and resumes exactly those on stop (no external
/// tools). `on_record_start`/`on_record_stop` run shell commands
/// fire-and-forget when a recording session begins/ends.  The child inherits
/// the daemon's environment and stdout/stderr (goes to the journal under
/// systemd --user).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HooksConfig {
    /// Pause the MPRIS players that are playing when recording starts; resume
    /// exactly those on stop. Media the user paused themselves is left alone.
    #[serde(default)]
    pub media_auto_pause: bool,
    /// Shell command run when recording starts.
    #[serde(default)]
    pub on_record_start: Option<String>,
    /// Shell command run when recording stops.
    #[serde(default)]
    pub on_record_stop: Option<String>,
}

/// Visual configuration for the recording overlay.
///
/// The shape is intentionally clamped tight (90–120 × 36–48) to keep the
/// gaussian-tapered bar layout legible. Themes pick the colors; if `colors`
/// is set, those override the theme.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayConfig {
    /// Theme name: `"carbon"` (default), `"ember"`, `"cyan"`, or `"custom"`.
    /// Unknown values fall back to `"ember"` with a warning, and so do the
    /// colors `"custom"` leaves unset.
    #[serde(default = "default_overlay_theme")]
    pub theme: String,
    /// Pill width in pixels (clamped to 90..=120).
    #[serde(default = "default_overlay_width")]
    pub width: u32,
    /// Pill height in pixels (clamped to 36..=48).
    #[serde(default = "default_overlay_height")]
    pub height: u32,
    /// Screen corner or edge the pill sits at: `"bottom-center"` (default),
    /// `"bottom-left"`, `"bottom-right"`, `"top-left"`, `"top-center"` or
    /// `"top-right"`. `-middle` is accepted for `-center`. Unknown values
    /// fall back to `"bottom-center"`; [`Config::validate`] warns.
    #[serde(default = "default_overlay_position")]
    pub position: String,
    /// Custom color overrides; honored when `theme = "custom"`.
    /// Hex strings: `#RGB`, `#RRGGBB`, or `#RRGGBBAA`.
    #[serde(default)]
    pub colors: Option<OverlayColors>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayColors {
    pub background: Option<String>,
    pub ring: Option<String>,
    pub recording: Option<String>,
    pub transcribing: Option<String>,
    /// Override color for the read-aloud "speaking" bars.
    pub speaking: Option<String>,
    pub glow: Option<String>,
}

fn default_overlay_theme() -> String {
    "carbon".to_string()
}
fn default_overlay_width() -> u32 {
    100
}
fn default_overlay_height() -> u32 {
    40
}
fn default_overlay_position() -> String {
    "bottom-center".to_string()
}

/// Where the overlay pill is placed on screen. See [`OverlayConfig::position`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayPosition {
    BottomLeft,
    #[default]
    BottomCenter,
    BottomRight,
    TopLeft,
    TopCenter,
    TopRight,
}

/// Horizontal placement of the overlay pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHAlign {
    Left,
    Center,
    Right,
}

impl OverlayPosition {
    /// Parse a config string (trimmed, case-insensitive). `None` if unknown.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "bottom-left" => Self::BottomLeft,
            "bottom-center" | "bottom-middle" => Self::BottomCenter,
            "bottom-right" => Self::BottomRight,
            "top-left" => Self::TopLeft,
            "top-center" | "top-middle" => Self::TopCenter,
            "top-right" => Self::TopRight,
            _ => return None,
        })
    }

    /// Canonical config spelling, also sent to the GNOME extension.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BottomLeft => "bottom-left",
            Self::BottomCenter => "bottom-center",
            Self::BottomRight => "bottom-right",
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
        }
    }

    /// Whether the pill sits at the top edge (and grows down from it).
    pub fn is_top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopCenter | Self::TopRight)
    }

    pub fn h_align(self) -> OverlayHAlign {
        match self {
            Self::BottomLeft | Self::TopLeft => OverlayHAlign::Left,
            Self::BottomCenter | Self::TopCenter => OverlayHAlign::Center,
            Self::BottomRight | Self::TopRight => OverlayHAlign::Right,
        }
    }
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            theme: default_overlay_theme(),
            width: default_overlay_width(),
            height: default_overlay_height(),
            position: default_overlay_position(),
            colors: None,
        }
    }
}

impl OverlayConfig {
    /// Width clamped to the supported range. Out-of-range values fall back
    /// silently to the nearest bound — we don't fail config load over UI.
    pub fn clamped_width(&self) -> u32 {
        self.width.clamp(90, 120)
    }
    pub fn clamped_height(&self) -> u32 {
        self.height.clamp(36, 48)
    }
    /// Parsed [`Self::position`]; unknown values fall back to the default.
    pub fn position(&self) -> OverlayPosition {
        OverlayPosition::parse(&self.position).unwrap_or_default()
    }
}

/// The agent overlay (`[agent_overlay]`): a row per active agent (its
/// state, what it does, how long), in a screen corner of its own. Only
/// drawn when `[[agents]]` has an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOverlayConfig {
    /// Show it. Unset: follow `[general] overlay`.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// `"orb"` (default) or `"face"`. Unknown values fall back to `"orb"`;
    /// [`Config::validate`] warns.
    #[serde(default = "default_agent_overlay_style")]
    pub style: String,
    /// `"bottom-right"` (default), `"bottom-left"`, `"top-right"` or
    /// `"top-left"`. Unknown values (a `-center` one too) fall back to
    /// `"bottom-right"`; [`Config::validate`] warns.
    #[serde(default = "default_agent_overlay_corner")]
    pub corner: String,
}

fn default_agent_overlay_style() -> String {
    AgentOverlayStyle::default().as_str().to_string()
}
fn default_agent_overlay_corner() -> String {
    AgentOverlayCorner::default().as_str().to_string()
}

impl Default for AgentOverlayConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            style: default_agent_overlay_style(),
            corner: default_agent_overlay_corner(),
        }
    }
}

impl AgentOverlayConfig {
    /// Whether it is shown, given `[general] overlay`.
    pub fn enabled(&self, general_overlay: bool) -> bool {
        self.enabled.unwrap_or(general_overlay)
    }
    /// Parsed [`Self::style`]; unknown values fall back to the default.
    pub fn style(&self) -> AgentOverlayStyle {
        AgentOverlayStyle::parse(&self.style).unwrap_or_default()
    }
    /// Parsed [`Self::corner`]; unknown values fall back to the default.
    pub fn corner(&self) -> AgentOverlayCorner {
        AgentOverlayCorner::parse(&self.corner).unwrap_or_default()
    }
}

/// How the agent overlay draws an agent. See [`AgentOverlayConfig::style`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentOverlayStyle {
    /// Rings and arcs in the state's color.
    #[default]
    Orb,
    /// A small face whose eyes and mouth show the state.
    Face,
}

impl AgentOverlayStyle {
    /// Parse a config string (trimmed, case-insensitive). `None` if unknown.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "orb" => Self::Orb,
            "face" => Self::Face,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orb => "orb",
            Self::Face => "face",
        }
    }
}

/// The screen corner of the agent overlay. See
/// [`AgentOverlayConfig::corner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentOverlayCorner {
    #[default]
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
}

impl AgentOverlayCorner {
    /// Parse a config string (trimmed, case-insensitive). `None` if unknown;
    /// an edge center is not a corner.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "bottom-right" => Self::BottomRight,
            "bottom-left" => Self::BottomLeft,
            "top-right" => Self::TopRight,
            "top-left" => Self::TopLeft,
            _ => return None,
        })
    }

    /// Canonical config spelling, also sent to the GNOME extension.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BottomRight => "bottom-right",
            Self::BottomLeft => "bottom-left",
            Self::TopRight => "top-right",
            Self::TopLeft => "top-left",
        }
    }

    /// Whether it sits at the top edge (rows stack down from it).
    pub fn is_top(self) -> bool {
        matches!(self, Self::TopRight | Self::TopLeft)
    }

    /// Whether it sits at the right edge.
    pub fn is_right(self) -> bool {
        matches!(self, Self::BottomRight | Self::TopRight)
    }
}

/// Parse a hex color string into ARGB bytes `[A, R, G, B]` matching the
/// overlay renderer's color format. Accepts `#RGB`, `#RRGGBB`, `#RRGGBBAA`.
/// Returns `None` for malformed input so callers can fall back to a theme
/// default.
///
/// Every byte is checked to be a hex digit before the string is sliced: a
/// multi-byte character (`#é1`) made the byte slices below panic, and a `+`
/// passed `from_str_radix`.
pub fn parse_hex_color(s: &str) -> Option<[u8; 4]> {
    let s = s.trim().trim_start_matches('#');
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (r, g, b, a) = match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1].repeat(2), 16).ok()?;
            let g = u8::from_str_radix(&s[1..2].repeat(2), 16).ok()?;
            let b = u8::from_str_radix(&s[2..3].repeat(2), 16).ok()?;
            (r, g, b, 255u8)
        }
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            (r, g, b, 255u8)
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            let a = u8::from_str_radix(&s[6..8], 16).ok()?;
            (r, g, b, a)
        }
        _ => return None,
    };
    Some([a, r, g, b])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "default_backend")]
    pub backend: String,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_silence_timeout")]
    pub silence_timeout_ms: u64,
    #[serde(default = "default_true")]
    pub notify: bool,
    /// Save finished dictations to `history.jsonl` for `whisrs log`. On by
    /// default. `false` stops new writes only: existing entries stay until
    /// `whisrs log --clear`.
    #[serde(default = "default_true")]
    pub history: bool,
    /// Enable filler word removal from transcriptions (built in for `en` and `ru`).
    #[serde(default)]
    pub remove_filler_words: bool,
    /// Custom filler words, for any language. Empty: the built-in list (`en`, `ru` only).
    #[serde(default)]
    pub filler_words: Vec<String>,
    /// Enable audio feedback (tones on start/stop/done).
    #[serde(default)]
    pub audio_feedback: bool,
    /// Volume for audio feedback (0.0 to 1.0).
    #[serde(
        default = "default_audio_feedback_volume",
        serialize_with = "serialize_f32_shortest"
    )]
    pub audio_feedback_volume: f32,
    /// Custom vocabulary — domain-specific terms, names, acronyms.
    /// Passed as a prompt hint to transcription backends to improve accuracy.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    /// Free-form prompt prepended to the vocabulary list before being sent to
    /// the transcription backend. Use this for sentence-style context (style,
    /// register, language hints) that doesn't fit a single-term vocabulary.
    /// Local whisper sends it with every dictation phrase or window it
    /// decodes, so it belongs in the language you dictate in: a prompt in
    /// another language pulls the transcript toward that language.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Enable system tray icon.
    #[serde(default = "default_true")]
    pub tray: bool,
    /// Enable the on-screen recording overlay.
    #[serde(default)]
    pub overlay: bool,
    /// Run every finished dictation through the shared `[llm]` backend, using
    /// [`Self::llm_instruction`], before the text is injected. Off by default,
    /// so existing setups keep typing the raw transcript.
    ///
    /// Unlike `[[llm_commands]]`, which does the same rewrite but needs a
    /// dedicated hotkey per entry, this is simply on for `whisrs toggle`.
    /// Batch dictation only. [`Config::validate`] warns on streaming backends,
    /// even when [`InputConfig::paste`] delays delivery until the stop.
    #[serde(default)]
    pub llm_post_process: bool,
    /// Instruction applied to the transcript when [`Self::llm_post_process`]
    /// is on — the LLM's "voice instruction", the same role an
    /// `[[llm_commands]]` entry's `instruction` plays.
    ///
    /// Deliberately *not* [`Self::prompt`]: that one is a hint for the
    /// *transcription* backend and never reaches the LLM. Defaults to a
    /// conservative cleanup pass so flipping the flag alone does something
    /// sensible; blank means "post-process nothing" (and is warned about).
    #[serde(default = "default_llm_instruction")]
    pub llm_instruction: String,
    /// Let whisrsd manage the user service for the llama.cpp preset.
    /// An unset choice leaves the service alone. A saved false opts out
    /// even when selecting the preset again.
    #[serde(default)]
    pub manage_llama_server: Option<bool>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            backend: default_backend(),
            language: default_language(),
            silence_timeout_ms: default_silence_timeout(),
            notify: true,
            history: true,
            remove_filler_words: false,
            filler_words: Vec::new(),
            audio_feedback: false,
            audio_feedback_volume: default_audio_feedback_volume(),
            vocabulary: Vec::new(),
            prompt: None,
            tray: true,
            overlay: false,
            llm_post_process: false,
            llm_instruction: default_llm_instruction(),
            manage_llama_server: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    #[serde(default = "default_device")]
    pub device: String,
    /// What decides whether anyone is speaking (auto-stop, the batch gate,
    /// phrase splits, recording speech): `"earshot"` (default, a small
    /// learned model) or `"rms"` (the 0.1.31 loudness test, unchanged).
    /// Unknown values fall back to `"earshot"`; [`Config::validate`] warns.
    /// A string, not an enum, so a typo never stops the config from loading.
    #[serde(default = "default_vad")]
    pub vad: String,
    /// What a dictation goes to a cloud batch backend as: `"wav"` (default,
    /// uncompressed) or `"opus"` (Ogg Opus, about a tenth of the bytes; needs
    /// the `opus` build feature). Recordings keep their own format. Unknown
    /// values fall back to `"wav"`; [`Config::validate`] warns. A string, not
    /// an enum, so a typo never stops the config from loading.
    #[serde(default = "default_upload_format")]
    pub upload_format: String,
}

impl AudioConfig {
    /// Parsed [`Self::vad`]; unknown values fall back to earshot.
    pub fn vad(&self) -> Vad {
        parse_vad(&self.vad).unwrap_or_default()
    }

    /// Parsed [`Self::upload_format`] as this build can send it: unknown
    /// values, and `"opus"` in a build without the `opus` feature, are WAV.
    pub fn upload_codec(&self) -> UploadCodec {
        match parse_upload_format(&self.upload_format) {
            Some(UploadCodec::Opus) if cfg!(feature = "opus") => UploadCodec::Opus,
            _ => UploadCodec::Wav,
        }
    }
}

/// `[audio] upload_format`: how a dictation is encoded for a cloud batch
/// backend (OpenAI, Groq, Deepgram REST, an ASR sidecar).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UploadCodec {
    /// 16 kHz mono 16-bit PCM WAV, as recorded.
    #[default]
    Wav,
    /// Ogg Opus at 24 kb/s, voice tuned.
    Opus,
}

/// Parse a `[audio] upload_format` value (trimmed, case-insensitive). `None`
/// if unknown.
pub fn parse_upload_format(s: &str) -> Option<UploadCodec> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "wav" => UploadCodec::Wav,
        "opus" => UploadCodec::Opus,
        _ => return None,
    })
}

/// Canonical `[audio] upload_format` spelling of `codec`.
pub fn upload_format_name(codec: UploadCodec) -> &'static str {
    match codec {
        UploadCodec::Wav => "wav",
        UploadCodec::Opus => "opus",
    }
}

fn default_upload_format() -> String {
    upload_format_name(UploadCodec::default()).to_string()
}

/// Parse a `[audio] vad` value (trimmed, case-insensitive). `None` if unknown.
pub fn parse_vad(s: &str) -> Option<Vad> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "earshot" => Vad::Earshot,
        "rms" => Vad::Rms,
        _ => return None,
    })
}

/// Canonical `[audio] vad` spelling of `vad`.
pub fn vad_name(vad: Vad) -> &'static str {
    match vad {
        Vad::Earshot => "earshot",
        Vad::Rms => "rms",
    }
}

fn default_vad() -> String {
    vad_name(Vad::default()).to_string()
}

/// Selects which keyboard-injection backend the daemon uses to type text.
///
/// On Wayland, the evdev/uinput backend emits raw keycodes that the
/// compositor reinterprets through the *active* XKB layout, so dictating
/// text that mixes scripts (e.g. Latin + Arabic, or any code-switching
/// between two keyboard layouts) gets garbled — characters absent from the
/// active layout cannot be produced. The Wayland virtual-keyboard backend
/// (`zwp_virtual_keyboard_v1`) ships its own keymap and types
/// layout-independently, so that class of bugs cannot happen.
///
/// On X11, uinput keys pass through the kernel's evdev queue to the X
/// server, and a fast burst overflows it: the server drops the rest of the
/// text. The opt-in XTEST backend sends keys straight to the X server
/// instead, bypassing that queue even at `key_delay_ms = 0`. `auto` never
/// picks it. It refuses to start on Xwayland and when an XKB option moved
/// Shift or Ctrl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum InjectorBackend {
    /// Use the Wayland virtual keyboard when the compositor supports
    /// `zwp_virtual_keyboard_v1`, otherwise fall back to evdev/uinput.
    #[default]
    Auto,
    /// Force the evdev/uinput backend (layout-dependent on Wayland).
    Uinput,
    /// Force `zwp_virtual_keyboard_v1` (errors at startup if unsupported).
    WaylandVk,
    /// Force the X11 XTEST extension (errors at startup without an X server,
    /// on Xwayland, or when an XKB option moved Shift or Ctrl).
    Xtest,
}

/// Input method that displays revisable dictation drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DraftProvider {
    #[default]
    Off,
    Ibus,
    Fcitx5,
}

// The original ibus_drafts switch also appears in profiles.
fn draft_provider<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<DraftProvider>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "a draft provider: off, ibus or fcitx5")]
    enum Setting {
        Provider(DraftProvider),
        Ibus(bool),
    }
    Ok(Some(match Setting::deserialize(d)? {
        Setting::Provider(provider) => provider,
        Setting::Ibus(true) => DraftProvider::Ibus,
        Setting::Ibus(false) => DraftProvider::Off,
    }))
}

/// Keyboard injection tuning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputConfig {
    /// Delay between individual key events, in milliseconds. Raise this if
    /// characters are dropped by TUIs that read stdin in raw mode (e.g.
    /// Node/Ink-based apps like Claude Code). The uinput backend treats 0 as
    /// 1: with no delay a burst overflows the kernel's input queue and the
    /// end of the text is lost. The XTEST backend (`backend = "xtest"`)
    /// honours 0, though an input method (ibus, fcitx) may still need a
    /// delay.
    #[serde(default = "default_key_delay_ms")]
    pub key_delay_ms: u64,
    /// How long to wait, in milliseconds, for physically held modifier keys
    /// (Super, Alt, Ctrl, Shift) to be released before sending a synthetic
    /// keystroke with a batch backend or in command mode (typing, paste,
    /// line clear, selection copy). Default 10000.
    ///
    /// A keystroke sent while a modifier is held becomes a shortcut: stopping
    /// a dictation with `Super+W` and keeping Super down would otherwise turn
    /// the typed text into `Super+<letter>` compositor binds. whisrs
    /// never types while a modifier is held. The check runs before every
    /// typed key, so a modifier pressed while the text is being typed
    /// pauses the typing, and the cap applies to each such wait. If one is
    /// still down when the cap runs out, typing stops there: the rest of the
    /// text (all of it if nothing was typed yet) is copied to the clipboard
    /// instead, and a warning is logged. Text already typed stays put.
    ///
    /// Streaming dictation waits without a cap before each typed key or the
    /// final paste. `whisrs cancel` ends the wait and discards any unsent text.
    ///
    /// `0` means don't wait: if a modifier is held, the rest of the text goes
    /// straight to the clipboard; otherwise it is typed at once. When
    /// `/dev/input` cannot be read, the check cannot see held keys and keys
    /// are sent as before.
    #[serde(default = "default_modifier_wait_ms")]
    pub modifier_wait_ms: u64,
    /// Keyboard-injection backend. `auto` (the recommended default) prefers
    /// the Wayland virtual keyboard when available and otherwise falls back
    /// to uinput. Set this to `wayland-vk` to fix garbled bilingual /
    /// code-switching dictation on Wayland, where the uinput
    /// backend can only emit characters present in the active XKB layout.
    /// On X11, `xtest` types through the X server and allows `key_delay_ms = 0`.
    #[serde(default)]
    pub backend: InjectorBackend,
    /// Inject text by clipboard paste (Ctrl+V) instead of typing keystrokes.
    ///
    /// The uinput backend emits raw keycodes that the compositor decodes
    /// through the target window's *active* XKB layout. On compositors without
    /// the Wayland virtual-keyboard protocol (e.g. KWin), when that active
    /// layout isn't the one whisrs detected — most commonly with per-window
    /// layouts (KDE `SwitchMode=WinClass`) or a non-US keymap — the output is
    /// garbled (`z`↔`y`, mangled punctuation, dropped accents). Pasting sends
    /// the text through the clipboard, which is layout-independent and
    /// Unicode-complete, so it comes out verbatim.
    ///
    /// Briefly replaces the clipboard and requires a target that supports
    /// paste. Streaming dictation collects the text and pastes it once when
    /// recording stops. With this off, it types as text arrives.
    #[serde(default)]
    pub paste: bool,
    /// Leave the injected text in the system clipboard as a manual-fix
    /// fallback for silent injection failures. Off by default.
    ///
    /// Injection can fail silently: a compositor that drops keystrokes from
    /// a freshly-created uinput device, a TUI that eats characters, a window
    /// that loses focus mid-injection. When it does, nothing on screen tells
    /// you the text was mangled or lost. With this on, the final text is
    /// always left in the clipboard afterwards, so a single Ctrl+V pastes
    /// exactly what was dictated and you can correct from there instead of
    /// re-dictating.
    ///
    /// What "afterwards" means per path:
    /// - Typing mode (`paste = false`): the text is copied after the
    ///   keystroke injection runs, whether that injection succeeded or
    ///   failed — the clipboard copy *is* the fallback for the failure case.
    ///   The exception is a held modifier that stops the typing at
    ///   [`Self::modifier_wait_ms`]: the clipboard then holds only the
    ///   untyped rest, so pasting it does not repeat the typed part.
    /// - Paste mode (`paste = true`): pasting already puts the text on the
    ///   clipboard, so the usual restore of the previous clipboard contents
    ///   is skipped entirely; the transcribed text simply stays there.
    /// - Streaming dictation: the full accumulated transcript is copied once
    ///   the recording stops. `whisrs cancel` copies nothing — cancel
    ///   discards, and it has to discard identically on both paths (the batch
    ///   path throws the audio away and never reaches an injection at all).
    ///
    /// Trade-off: the clipboard is clobbered on every dictation — anything
    /// copied beforehand is gone, and it is not restored. That is the point
    /// of the feature (the fallback only works because the text is there),
    /// but it also means the clipboard no longer survives a dictation. In
    /// paste mode a non-text clipboard (an image, a file list) is still
    /// protected: an unreadable clipboard makes the paste path fall back to
    /// typing without touching the clipboard, since overwriting content that
    /// can never be restored is worse than losing the fallback.
    #[serde(default)]
    pub clipboard_fallback: bool,
    /// Copy-only mode: the final text is written to the system clipboard
    /// and never injected at the cursor — no keystrokes, no Ctrl+V.
    ///
    /// This is the terminal form of [`Self::clipboard_fallback`]: instead
    /// of *also* copying after injecting, the clipboard *is* the output.
    /// Dictation then works like a "dictate to clipboard" tool — record,
    /// stop, paste wherever you like. Command mode follows the same rule:
    /// the rewritten text lands in the clipboard and the selection is left
    /// untouched.
    ///
    /// Takes precedence over both `paste` and `clipboard_fallback` (they
    /// become no-ops), so `whisrsd` never injects while this is set.
    #[serde(default)]
    pub clipboard_only: bool,
    /// Show revisable drafts in the selected input method's popup.
    #[serde(default, alias = "ibus_drafts", deserialize_with = "draft_provider")]
    pub drafts: Option<DraftProvider>,
    /// With `backend = "xtest"`, type a character the active XKB group
    /// lacks (Latin while a Hebrew layout is active, or an emoji) on a
    /// keycode the keymap leaves empty, bound to that character for the
    /// length of the text, instead of pasting it through the clipboard.
    /// Each binding is one keymap change, which every X client sees; they
    /// are undone after the text. Off by default; other backends ignore it.
    /// Applies when the keyboard is next created (daemon restart).
    #[serde(default)]
    pub xtest_spare_keycodes: bool,
    /// Extra window classes to treat as terminal emulators, checked alongside
    /// the built-in list. Empty by default.
    ///
    /// Terminal detection picks Ctrl+Shift+C / Ctrl+Shift+V over Ctrl+C /
    /// Ctrl+V and, in command mode, sends Ctrl+A then Ctrl+K to clear the
    /// prompt line before injecting. That last one *empties the field* if it
    /// fires in a GUI text input, so the built-in list stays
    /// conservative and this is the explicit, opt-in escape hatch for the two
    /// cases it cannot know about: an `st` build with a custom `termname` in
    /// `config.h`, and scratchpad/dropdown classes such as `Alacritty-float`,
    /// `kitty-dropdown` or `wezterm-quake`.
    ///
    /// Entries are compared case-insensitively against the *whole* focused
    /// window class. They are never substring-matched, and they never go
    /// through the reverse-DNS leaf stage the built-in list uses — so listing
    /// a generic name like `warp` matches a window whose class is exactly
    /// `warp`, and leaves `app.drey.Warp` (GNOME's Magic Wormhole client)
    /// alone. Write the class exactly as the compositor reports it
    /// (`hyprctl activewindow`, `niri msg focused-window`, `swaymsg -t
    /// get_tree`, `xprop WM_CLASS`). Sway reports `app_id` for Wayland views
    /// and `window_properties.class` for XWayland ones, falling back to
    /// `window_properties.instance`; on X11 the class is the second of the two
    /// strings in `WM_CLASS`, falling back to the first.
    #[serde(default)]
    pub terminal_classes: Vec<String>,
}

impl InputConfig {
    pub fn drafts(&self) -> DraftProvider {
        self.drafts.unwrap_or_default()
    }
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            key_delay_ms: default_key_delay_ms(),
            modifier_wait_ms: default_modifier_wait_ms(),
            backend: InjectorBackend::default(),
            paste: false,
            clipboard_fallback: false,
            clipboard_only: false,
            drafts: None,
            xtest_spare_keycodes: false,
            terminal_classes: Vec::new(),
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: default_device(),
            vad: default_vad(),
            upload_format: default_upload_format(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepgramConfig {
    /// Optional in the config file: an empty value means "use
    /// `WHISRS_DEEPGRAM_API_KEY` from the environment" (validation and the
    /// backend factories treat an empty key as absent).
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_deepgram_model")]
    pub model: String,
    /// Deepgram `smart_format`: punctuation, capitals and formatted numbers.
    /// Default true: off, the text has no punctuation or capitals, except in
    /// dictation with `paragraphs` on.
    #[serde(default = "default_true")]
    pub smart_format: bool,
    /// Deepgram `numerals`: numbers as digits, ordinals and small ones too.
    #[serde(default)]
    pub numerals: bool,
    /// Deepgram `paragraphs`: dictation on `backend = "deepgram"` is typed
    /// broken into paragraphs. Recordings and `deepgram-streaming` ignore it.
    #[serde(default)]
    pub paragraphs: bool,
}

impl DeepgramConfig {
    /// The formatting flags this section asks for, as the request builder
    /// takes them.
    pub fn format(&self) -> deepgram::DeepgramFormat {
        deepgram::DeepgramFormat {
            smart_format: self.smart_format,
            numerals: self.numerals,
            paragraphs: self.paragraphs,
        }
    }
}

impl Default for DeepgramConfig {
    /// The serde defaults: written out, since a derive would turn
    /// `smart_format` off.
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: default_deepgram_model(),
            smart_format: true,
            numerals: false,
            paragraphs: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroqConfig {
    /// Optional in the config file: an empty value means "use
    /// `WHISRS_GROQ_API_KEY` from the environment" (validation and the
    /// backend factories treat an empty key as absent).
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_groq_model")]
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiConfig {
    /// Optional in the config file: an empty value means "use
    /// `WHISRS_OPENAI_API_KEY` from the environment" (validation and the
    /// backend factories treat an empty key as absent).
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_openai_model")]
    pub model: String,
    /// Expected input languages for gpt-live-transcribe or gpt-transcribe on
    /// `openai-realtime`. Overrides `[general] language`; a per-session `-l`
    /// overrides it in turn. An empty list preserves the single-language/auto
    /// behavior.
    #[serde(default)]
    pub languages: Vec<String>,
}

/// Optional speech for read-aloud and agent replies.
///
/// Use `..TtsConfig::default()` in struct literals to keep normal speed and full volume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsConfig {
    /// Whether read-selection-aloud is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Speech provider, `groq` (default), `deepgram` or `tts-sidecar`
    /// (alias `openai-compat`).
    #[serde(default = "default_tts_backend")]
    pub backend: String,
    /// TTS model identifier (backend-specific). When omitted, each backend
    /// applies its own sensible default (see [`crate::tts::create_backend`]),
    /// so switching `backend` works without also hand-editing the model.
    #[serde(default)]
    pub model: Option<String>,
    /// Voice name (backend-specific). When omitted, the backend's default
    /// voice is used.
    #[serde(default)]
    pub voice: Option<String>,
    /// Local playback speed for read-aloud and agent replies (0.5 to 2.0).
    #[serde(default = "normal_playback", serialize_with = "serialize_f32_shortest")]
    pub speed: f32,
    /// Speech volume (0.0 to 1.0), independent of the feedback tones.
    #[serde(default = "normal_playback", serialize_with = "serialize_f32_shortest")]
    pub volume: f32,
    /// Audio response format requested from the API: `"wav"` (default), or
    /// `"pcm"` (raw 16-bit samples, which get a WAV header before playback).
    /// On OpenRouter, which refuses `"wav"`, the `tts-sidecar` backend asks
    /// for `"pcm"` instead.
    #[serde(default = "default_tts_response_format")]
    pub response_format: String,
    /// Optional dedicated API key; falls back to the backend's key when absent.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Endpoint URL for the `tts-sidecar` backend (OpenAI-compatible
    /// `/v1/audio/speech`). Ignored by other backends.
    #[serde(default)]
    pub url: Option<String>,
}

impl TtsConfig {
    /// The speed to play at, using normal speed for an invalid setting.
    pub fn playback_speed(&self) -> f32 {
        if (0.5..=2.0).contains(&self.speed) {
            self.speed
        } else {
            normal_playback()
        }
    }

    /// The gain to apply, leaving speech unchanged for an invalid setting.
    pub fn playback_volume(&self) -> f32 {
        if (0.0..=1.0).contains(&self.volume) {
            self.volume
        } else {
            normal_playback()
        }
    }

    /// Warn when loading a legacy profile, and refuse only the speech request.
    /// Name the settings the next provider would otherwise inherit.
    pub(crate) fn openai_retirement_message(&self) -> String {
        let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        let keys: Vec<&str> = [
            ("model", set(&self.model)),
            ("voice", set(&self.voice)),
            (
                "api_key",
                self.api_key.as_deref().is_some_and(|k| !k.is_empty()),
            ),
        ]
        .into_iter()
        .filter_map(|(key, set)| set.then_some(key))
        .collect();
        let unset = match keys.as_slice() {
            [] => String::new(),
            [key] => format!(", unset [tts] {key}"),
            [rest @ .., last] => format!(", unset [tts] {} and {last}", rest.join(", ")),
        };
        format!(
            "[tts] backend = \"openai\" is no longer available. \
             Switch to groq, deepgram or tts-sidecar{unset}."
        )
    }
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: default_tts_backend(),
            model: None,
            voice: None,
            speed: normal_playback(),
            volume: normal_playback(),
            response_format: default_tts_response_format(),
            api_key: None,
            url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalWhisperConfig {
    /// Path to the ggml model file. Optional in `config.toml`: a
    /// `[local-whisper]` section kept only for `segmentation` gets
    /// [`default_whisper_model_path`], the same path `whisrs setup`
    /// downloads to.
    #[serde(default = "default_whisper_model_path")]
    pub model_path: String,
    /// Streaming segmentation strategy: `"silence"` (default) splits audio
    /// into phrases at natural pauses and decodes each exactly once;
    /// `"window"` is the legacy overlapping sliding window with text dedup;
    /// `"none"` turns streaming off, so nothing is typed until recording
    /// stops and the whole recording is decoded then. Past 28 s that, like
    /// every batch call (command mode and `[[llm_commands]]` in every mode),
    /// is decoded in windows of at most 28 s, cut at pauses (or at 28 s in
    /// continuous speech).
    #[serde(default = "default_local_whisper_segmentation")]
    pub segmentation: String,
    /// Milliseconds of continuous silence that ends a phrase in `"silence"`
    /// segmentation mode. Recordings and batch calls past 28 s are cut with
    /// it too, capped at 900 ms.
    #[serde(default = "default_phrase_silence_ms")]
    pub phrase_silence_ms: u64,
    /// Turn on whisper.cpp flash attention when the model loads. Off by
    /// default: it only helps on some GPU builds and can change output
    /// slightly.
    #[serde(default)]
    pub flash_attn: bool,
}

impl LocalWhisperConfig {
    /// Config for `model_path` with default segmentation settings.
    pub fn new(model_path: String) -> Self {
        Self {
            model_path,
            segmentation: default_local_whisper_segmentation(),
            phrase_silence_ms: default_phrase_silence_ms(),
            flash_attn: false,
        }
    }

    /// Whether `segmentation` is `"none"`, in which case dictation with
    /// local-whisper does not stream and takes the batch path.
    ///
    /// Matches `SegmentationMode::parse` in the backend (trimmed,
    /// case-insensitive). That type is not reachable from here: the module
    /// is replaced by a stub when the `local-whisper` feature is off.
    pub fn is_unsegmented(&self) -> bool {
        self.segmentation.trim().eq_ignore_ascii_case("none")
    }
}

impl Default for LocalWhisperConfig {
    /// What a fully absent `[local-whisper]` section resolves to. Matches
    /// what serde builds for a section that omits every key, so the daemon
    /// loads the same model either way.
    fn default() -> Self {
        Self::new(default_whisper_model_path())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalVoskConfig {
    /// Path to the Vosk model directory. Optional in `config.toml`: empty is
    /// the modelled "absent" state and [`Config::validate`] warns on it.
    #[serde(default)]
    pub model_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalParakeetConfig {
    /// Path to the Parakeet model directory. Optional in `config.toml`: empty
    /// is the modelled "absent" state and [`Config::validate`] warns on it.
    #[serde(default)]
    pub model_path: String,
}

/// `[local-transcribe]`: the transcribe-cpp model the `whisrs-engine`
/// worker runs, and where.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalTranscribeConfig {
    /// A catalog id ([`catalog::TRANSCRIBE_MODELS`]), whose file `whisrs
    /// setup` downloads into the models folder, or the path of any `.gguf`
    /// transcribe-cpp loads (not checksummed). Unset or blank:
    /// [`default_transcribe_model`] for `[general] language`.
    ///
    /// [`catalog::TRANSCRIBE_MODELS`]: crate::config::catalog::TRANSCRIBE_MODELS
    #[serde(default)]
    pub model: Option<String>,
    /// Where the model runs.
    #[serde(default)]
    pub device: TranscribeDevice,
}

/// `[local-transcribe] device`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscribeDevice {
    /// The GPU when this build has a GPU backend and the machine a GPU,
    /// else the CPU.
    #[default]
    Auto,
    Cpu,
    /// The GPU, or an error.
    Gpu,
}

/// The model file `[local-transcribe]` loads.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscribeModelFile {
    /// The file: in the models folder for a catalog id, downloaded or
    /// not; else the path as written.
    pub path: PathBuf,
    /// The catalog entry, for a catalog id; `None` for a path.
    pub entry: Option<&'static TranscribeModel>,
}

impl LocalTranscribeConfig {
    /// The file `model` names: a catalog id is its file in the models
    /// folder (where `whisrs setup` downloads it, beside the whisper
    /// models), anything else a full path, `~` expanded. With `model` unset
    /// or blank, [`default_transcribe_model`] for `language`. `None` when no
    /// catalog model lists that language, or `model` is neither an id nor a
    /// full path.
    pub fn model_file(&self, language: &str) -> Option<TranscribeModelFile> {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let entry = match model {
            Some(model) => match find_transcribe_model(model) {
                Some(entry) => entry,
                None => {
                    return Some(TranscribeModelFile {
                        path: transcribe_model_path(model)?,
                        entry: None,
                    })
                }
            },
            None => default_transcribe_model(language)?,
        };
        Some(TranscribeModelFile {
            path: crate::config::setup::default_model_dir().join(entry.file),
            entry: Some(entry),
        })
    }

    /// Why `model` names no file at all: it is set, and neither a catalog
    /// id nor a full path. `None` when it is unset or names one.
    fn model_refusal(&self) -> Option<String> {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())?;
        if find_transcribe_model(model).is_some() || transcribe_model_path(model).is_some() {
            return None;
        }
        let ids: Vec<&str> = TRANSCRIBE_MODELS.iter().map(|m| m.id).collect();
        Some(format!(
            "[local-transcribe] model = \"{model}\" is neither a catalog model nor a full path. \
             Use one of {}, or the full path of a .gguf file (from / or ~/).",
            ids.join(", ")
        ))
    }
}

/// The catalog model `[local-transcribe]` runs when `model` is unset, and
/// the one `whisrs setup` writes, for `language` (`[general] language`):
/// Parakeet Unified for English, Cohere Transcribe 2 Nano for `auto` (it
/// detects the language), else the first of Nano and Parakeet TDT v3 that
/// lists it. A tag (`pt-BR`) counts as its primary subtag
/// ([`transcribe_language`]). `None` when neither lists it: that language
/// needs `local-whisper`.
pub fn default_transcribe_model(language: &str) -> Option<&'static TranscribeModel> {
    let Some(language) = transcribe_language(language) else {
        return find_transcribe_model("cohere-2-nano");
    };
    let english = find_transcribe_model("parakeet-unified-en")?;
    if english.lists_language(&language) {
        return Some(english);
    }
    ["cohere-2-nano", "parakeet-v3"]
        .into_iter()
        .filter_map(find_transcribe_model)
        .find(|model| model.lists_language(&language))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrSidecarConfig {
    #[serde(default = "default_asr_sidecar_url")]
    pub url: String,
    #[serde(default = "default_asr_sidecar_model")]
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
    /// Additional text parts sent with each transcription request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_fields: BTreeMap<String, String>,
}

impl AsrSidecarConfig {
    /// Extra fields must leave the audio, transcription settings and timing
    /// negotiation to whisrs, even when a particular request omits them.
    pub fn validate_extra_field_name(name: &str) -> Result<(), WhisrsError> {
        let reason = match name {
            "file"
            | "model"
            | "language"
            | "hotwords"
            | "response_format"
            | "timestamp_granularities"
            | "timestamp_granularities[]" => {
                "is reserved by whisrs. Remove it from the extra fields"
            }
            _ if name.trim().is_empty() => "is blank. Give the field a name",
            _ if name.trim() != name => "has surrounding whitespace. Remove it",
            _ if name.chars().any(char::is_control) || name.contains(['"', '\\']) => {
                "is invalid. Remove control characters, double quotes and backslashes"
            }
            _ => return Ok(()),
        };
        Err(WhisrsError::Config(format!(
            "[asr-sidecar.extra_fields] field name {name:?} {reason}"
        )))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAiCompatibleRealtimeConfig {
    /// WebSocket endpoint. Optional in `config.toml` so that omitting it
    /// reaches [`Config::validate`]'s "no WebSocket URL configured" error
    /// instead of failing the whole-config parse.
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_openai_compatible_realtime_model")]
    pub model: String,
    #[serde(default = "default_openai_compatible_realtime_profile")]
    pub profile: String,
    #[serde(default = "default_openai_compatible_realtime_turn_detection")]
    pub turn_detection: String,
    #[serde(default)]
    pub api_key: Option<String>,
}

/// What [`Config::validate`] does about a cloud backend with no API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingKey {
    /// An error: the daemon cannot transcribe with this config as it is.
    Refuse,
    /// A warning naming where the daemon has to find `var` instead.
    Warn,
}

impl MissingKey {
    /// The key in `var` is missing: `refusal` as the error, or a warning.
    fn missing(
        self,
        warnings: &mut Vec<ConfigWarning>,
        var: &str,
        refusal: &str,
    ) -> Result<(), WhisrsError> {
        match self {
            MissingKey::Refuse => Err(WhisrsError::Config(refusal.to_string())),
            MissingKey::Warn => {
                warnings.push(ConfigWarning {
                    message: format!(
                        "no API key in config.toml: the daemon needs {var} in its own \
                         environment (systemd Environment=, environment.d, or the OpenRC \
                         conf.d file)"
                    ),
                });
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod missing_key_tests {
    use super::*;

    /// A cloud backend with no key refuses to validate, as the daemon's
    /// startup check says, but only warns for a write, naming where the
    /// daemon looks; any other error still refuses.
    #[test]
    fn a_missing_key_only_warns_for_a_write() {
        for (backend, var) in [
            ("groq", "WHISRS_GROQ_API_KEY"),
            ("deepgram-streaming", "WHISRS_DEEPGRAM_API_KEY"),
            ("openai-realtime", "WHISRS_OPENAI_API_KEY"),
        ] {
            // Validation reads this process's env.
            if std::env::var_os(var).is_some() {
                continue;
            }
            let config: Config =
                toml::from_str(&format!("[general]\nbackend = \"{backend}\"\n")).unwrap();
            let err = config.validate().expect_err(backend).to_string();
            assert!(err.contains("no API key"), "{backend}: {err}");
            let warnings = config.validate_to_write().expect("written with a warning");
            assert!(
                warnings.iter().any(|w| w
                    .message
                    .contains(&format!("needs {var} in its own environment"))),
                "{backend}"
            );
        }
        let no_url: Config =
            toml::from_str("[general]\nbackend = \"asr-sidecar\"\n[asr-sidecar]\nurl = \"\"\n")
                .unwrap();
        assert!(no_url.validate_to_write().is_err());
    }
}

fn default_backend() -> String {
    "groq".to_string()
}
/// The `[local-whisper] model_path` a config gets when the section omits it.
///
/// Single source for the path `whisrs setup` downloads to: it is the serde
/// default on [`LocalWhisperConfig::model_path`], the fallback
/// [`Config::validate`] checks for existence, and (via
/// [`LocalWhisperConfig::default`]) the fallback the daemon's backend factory
/// uses when the whole section is absent.
///
/// `pub` rather than private like the other `default_*` helpers because that
/// factory lives in the `whisrsd` binary crate, which cannot see items private
/// to this one. Its `local_whisper_fallback_is_the_shared_default` test names
/// this function so the pin is a shared reference and not a fourth copy of the
/// literal, which is the divergence the pin exists to catch.
pub fn default_whisper_model_path() -> String {
    crate::config::setup::default_model_dir()
        .join("ggml-base.en.bin")
        .to_string_lossy()
        .to_string()
}
fn default_language() -> String {
    "en".to_string()
}
fn default_silence_timeout() -> u64 {
    2000
}
fn default_true() -> bool {
    true
}
fn default_device() -> String {
    "default".to_string()
}
fn default_audio_feedback_volume() -> f32 {
    0.5
}
fn normal_playback() -> f32 {
    1.0
}

/// An `f32` as the shortest decimal that reads back as it. TOML floats are
/// `f64`, and widening an `f32` turns a hand-written `0.3` into
/// `0.30000001192092896` on every save.
fn serialize_f32_shortest<S: serde::Serializer>(
    value: &f32,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let shortest = value
        .to_string()
        .parse::<f64>()
        .unwrap_or(f64::from(*value));
    serializer.serialize_f64(shortest)
}
/// Default toggle-path post-processing instruction. Conservative on purpose:
/// dictation is content, not a request, so the out-of-the-box behavior is a
/// cleanup pass that must not reword anything.
fn default_llm_instruction() -> String {
    "Fix punctuation, capitalization and obvious transcription errors in the following text. \
     Keep the wording and the meaning unchanged. Return only the corrected text, with no \
     explanations and no quotes."
        .to_string()
}
fn default_key_delay_ms() -> u64 {
    2
}
fn default_modifier_wait_ms() -> u64 {
    10_000
}
/// The `[deepgram] model` a config gets when the section omits it.
///
/// `pub(crate)` so `whisrs setup` writes this rather than its own copy of the
/// string. It is the single source for the default: [`Config::deepgram_model`]
/// routes through it, and the daemon's model resolution routes through that.
pub(crate) fn default_deepgram_model() -> String {
    "nova-3".to_string()
}
fn default_groq_model() -> String {
    "whisper-large-v3-turbo".to_string()
}
fn default_openai_model() -> String {
    "gpt-transcribe".to_string()
}
fn default_tts_backend() -> String {
    "groq".to_string()
}
fn default_tts_response_format() -> String {
    "wav".to_string()
}
fn default_local_whisper_segmentation() -> String {
    "silence".to_string()
}
pub(crate) fn default_phrase_silence_ms() -> u64 {
    400
}
fn default_asr_sidecar_url() -> String {
    "http://127.0.0.1:8765/transcribe".to_string()
}
pub(crate) fn default_asr_sidecar_model() -> String {
    "microsoft/VibeVoice-ASR-HF".to_string()
}
fn default_openai_compatible_realtime_model() -> String {
    "Whisper-Tiny".to_string()
}
fn default_openai_compatible_realtime_profile() -> String {
    "lemonade".to_string()
}
fn default_openai_compatible_realtime_turn_detection() -> String {
    "server-vad".to_string()
}

/// Return the path to the configuration file.
pub fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("whisrs")
        .join("config.toml")
}

// ---------------------------------------------------------------------------
// Config validation
// ---------------------------------------------------------------------------

/// A warning about a configuration issue (non-fatal).
#[derive(Debug, Clone)]
pub struct ConfigWarning {
    pub message: String,
}

impl std::fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// One step of a path into a parsed `config.toml` document: a table key or an
/// index into an array of tables (`[[llm_commands]]`).
#[derive(Debug, Clone)]
enum Seg {
    Key(String),
    Index(usize),
}

/// Keys in a parsed `config.toml` document that the configuration schema
/// does not know.
///
/// The known set is derived from serde itself: the parsed [`Config`] is
/// serialized back into a `toml::Table`, and the two tables are diffed
/// recursively. A key present in the document but absent from the
/// reserialization is a *candidate* the running binary may have silently
/// dropped; `key_is_ignored` then confirms each one by pruning it and
/// re-parsing. This avoids a hand-maintained field-name list, which would go
/// stale, and avoids a new dependency.
///
/// Returns `[]` when the document is not valid TOML or does not deserialize,
/// because those cases already produce their own error in the daemon's
/// `load_config`.
pub fn unknown_config_keys(contents: &str) -> Vec<String> {
    let mut unknown: Vec<String> = unknown_config_key_paths(contents)
        .iter()
        .map(|path| render_path(path))
        .collect();
    unknown.sort();
    unknown.dedup();
    unknown
}

/// [`unknown_config_keys`], each key beside its path (its table keys, an
/// array index in decimal), so a profile merge can tell which file set it.
pub(crate) fn unknown_config_keys_with_paths(contents: &str) -> Vec<(Vec<String>, String)> {
    let mut unknown: Vec<(Vec<String>, String)> = unknown_config_key_paths(contents)
        .iter()
        .map(|path| {
            let keys = path
                .iter()
                .map(|seg| match seg {
                    Seg::Key(key) => key.clone(),
                    Seg::Index(index) => index.to_string(),
                })
                .collect();
            (keys, render_path(path))
        })
        .collect();
    unknown.sort_by(|a, b| a.1.cmp(&b.1));
    unknown.dedup_by(|a, b| a.1 == b.1);
    unknown
}

/// Everything the unknown-key analysis derives from one config file: the parsed
/// document, the reserialized (schema-known) view of it, and the confirmed
/// unknown key paths. Kept together so a caller that needs more than the
/// rendered list ([`PreservedKeys`]) never repeats the expensive confirmation.
struct UnknownKeyScan {
    document: toml::Table,
    known: toml::Value,
    paths: Vec<Vec<Seg>>,
}

/// Why a config file has no unknown-key scan, and so no [`PreservedKeys`] set
/// describing it.
///
/// Every variant means the same thing to a caller about to rewrite the file:
/// there is no preserve set for these bytes, so merging the reserialized struct
/// into them would delete every key the schema does not carry. The
/// [`Self::summary`] completes the sentence "existing config at `<path>` ...",
/// which is how `write_config_to` reports the divert. There is no `Display`,
/// and `Debug` names only the variant: the errors' own text quotes the file,
/// which can hold an API key.
pub(crate) enum UndescribableConfig {
    /// Not valid TOML at all.
    Unparseable(toml::de::Error),
    /// Valid TOML that does not deserialize into [`Config`]: a type error, or an
    /// alias section beside the canonical one (`duplicate field`).
    NotAConfig(toml::de::Error),
    /// A [`Config`] that does not survive `toml::Value::try_from`, so there is
    /// nothing to diff the document against. Unreachable today — every field is
    /// `#[serde(default)]` and the `Option` sections serialize as omitted — and
    /// named rather than folded into the others so that if a field ever does
    /// stop reserializing, the divert is the documented outcome instead of a
    /// silent merge against an empty preserve set.
    Unserializable,
}

impl UndescribableConfig {
    /// Why, completing "existing config at `<path>` ...", with where in
    /// `contents` (the text it was read from) it went wrong when that is
    /// known. Nothing of the text is quoted.
    pub(crate) fn summary(&self, contents: &str) -> String {
        let (what, span) = match self {
            Self::Unparseable(e) => ("is not valid TOML", e.span()),
            Self::NotAConfig(e) => ("does not deserialize into a whisrs config", e.span()),
            Self::Unserializable => ("does not round-trip through the config schema", None),
        };
        with_position(what, contents, span)
    }
}

impl fmt::Debug for UndescribableConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unparseable(_) => "Unparseable",
            Self::NotAConfig(_) => "NotAConfig",
            Self::Unserializable => "Unserializable",
        })
    }
}

/// `what`, then where the byte `span` starts in `contents`, as
/// `(line 3, column 10)`: a position, never the line itself.
pub(crate) fn with_position(
    what: &str,
    contents: &str,
    span: Option<std::ops::Range<usize>>,
) -> String {
    let Some(span) = span else {
        return what.to_string();
    };
    let (mut line, mut column) = (1, 1);
    for (at, c) in contents.char_indices() {
        if at >= span.start {
            break;
        }
        if c == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    format!("{what} (line {line}, column {column})")
}

/// Run the diff prefilter and the pruning confirmation over `contents`.
///
/// Fails in exactly the cases [`unknown_config_keys`] reports nothing for: not
/// valid TOML, valid TOML that does not deserialize, or a `Config` that does not
/// reserialize.
fn scan_unknown_keys(contents: &str) -> Result<UnknownKeyScan, UndescribableConfig> {
    let document = contents
        .parse::<toml::Table>()
        .map_err(UndescribableConfig::Unparseable)?;
    let config = toml::from_str::<Config>(contents).map_err(UndescribableConfig::NotAConfig)?;
    let known = toml::Value::try_from(&config).map_err(|_| UndescribableConfig::Unserializable)?;
    let mut candidates = Vec::new();
    diff_config_tables(
        &document,
        known.as_table().expect("Config serializes to a table"),
        &[],
        &mut candidates,
    );
    // The diff is only a prefilter, so a valid config pays for nothing: with no
    // candidates there is no second parse.
    let paths = candidates
        .into_iter()
        .filter(|path| key_is_ignored(&document, &known, path))
        .collect();
    Ok(UnknownKeyScan {
        document,
        known,
        paths,
    })
}

/// The confirmed-unknown key paths of `contents`, before rendering. Same walk
/// (and same cost) as [`unknown_config_keys`], which is its only difference
/// from that function's `Vec<String>`.
fn unknown_config_key_paths(contents: &str) -> Vec<Vec<Seg>> {
    scan_unknown_keys(contents)
        .map(|scan| scan.paths)
        .unwrap_or_default()
}

/// The one message the user gets about unknown config keys, shared by every
/// path that loads a config: the daemon at startup, `whisrs setup`, and
/// `whisrs config`.
///
/// Returns `None` when there is nothing to report: the running binary does not
/// read these keys. `write_config` keeps almost all of them in the file rather
/// than deleting them — the exception is a section that is entirely unknown but
/// whose *name* is a serde alias for one the writer emits (`[asr]`,
/// `[vibevoice]`, `[local]`), which is dropped whole so the rewritten file
/// cannot carry both spellings (see [`PreservedKeys`]).
pub fn unknown_keys_warning(config_path: &Path, unknown: &[String]) -> Option<String> {
    if unknown.is_empty() {
        return None;
    }
    Some(format!(
        "Unknown keys in config at {} ignored: {}",
        config_path.display(),
        unknown.join(", ")
    ))
}

/// The confirmed-unknown keys of one config file, shaped like the document so
/// the format-preserving writer can look them up as it walks it.
///
/// `write_config` rebuilds the on-disk file to mirror the [`Config`] struct,
/// which would delete every key the struct does not know about, including the
/// very typo the load-time warning just told the user to fix. Keys named here
/// survive that rewrite.
///
/// Build this from the *on-disk* text on every write, never from the fresh
/// serialization and never cached: it describes bytes that are already in the
/// file, and a stale set would make repeated writes non-byte-stable.
#[derive(Debug, Default)]
pub(crate) struct PreservedKeys {
    /// Confirmed-unknown leaf keys at this level.
    leaves: BTreeSet<String>,
    /// Sub-tables holding preserved paths.
    tables: BTreeMap<String, PreservedKeys>,
    /// Array-of-tables elements holding preserved paths, keyed by their
    /// **on-disk** index — `Seg::Index` comes from walking the document, so a
    /// caller that has re-matched entries must not index with a fresh one.
    elements: BTreeMap<usize, PreservedKeys>,
    /// Whether deleting the *whole* on-disk table this node describes leaves a
    /// file that still deserializes to the same [`Config`]. See
    /// [`PreservedKeys::table_prunable`].
    table_prunable: bool,
}

/// The empty set, returned for every level of the document with nothing to
/// preserve — which is every level of a config that has no unknown keys.
static EMPTY_PRESERVED: PreservedKeys = PreservedKeys {
    leaves: BTreeSet::new(),
    tables: BTreeMap::new(),
    elements: BTreeMap::new(),
    table_prunable: false,
};

impl PreservedKeys {
    /// See [`EMPTY_PRESERVED`].
    pub(crate) const EMPTY: &'static PreservedKeys = &EMPTY_PRESERVED;

    /// Collect the confirmed-unknown keys of a config file.
    ///
    /// Fails rather than returning an empty set when the file cannot be
    /// described at all, so a caller that is about to merge into those bytes
    /// cannot mistake "nothing to preserve" for "nothing describable here".
    /// The empty set means the file was understood and has no
    /// unknown keys; [`UndescribableConfig`] means the merge must not run.
    pub(crate) fn from_config_str(contents: &str) -> Result<Self, UndescribableConfig> {
        let scan = scan_unknown_keys(contents)?;
        let mut root = Self::default();
        for path in &scan.paths {
            root.insert(path);
        }
        root.record_prunable_tables(&scan.document, &scan.document, &scan.known, &[]);
        Ok(root)
    }

    /// True when nothing at this level (or below it) is preserved.
    pub(crate) fn is_empty(&self) -> bool {
        self.leaves.is_empty() && self.tables.is_empty() && self.elements.is_empty()
    }

    /// Whether `key` is a confirmed-unknown leaf at this level.
    pub(crate) fn contains_leaf(&self, key: &str) -> bool {
        self.leaves.contains(key)
    }

    /// The node for the sub-table `key`, or the empty set.
    pub(crate) fn table(&self, key: &str) -> &PreservedKeys {
        self.tables.get(key).unwrap_or(Self::EMPTY)
    }

    /// The node for the array-of-tables element at **on-disk** `index`, or the
    /// empty set.
    pub(crate) fn element(&self, index: usize) -> &PreservedKeys {
        self.elements.get(&index).unwrap_or(Self::EMPTY)
    }

    /// Whether removing this node's entire on-disk table would leave a file
    /// that still deserializes to the same [`Config`] — true for `[bogus]`,
    /// false for `[asr]`.
    ///
    /// Only the writer can tell whether that question is even being asked:
    /// keeping a whole table matters only when the table is *absent from the
    /// fresh serialization*, and this module cannot see the fresh document.
    /// So the answer is recorded here and consulted there, in
    /// `write::is_preserved`, which by construction runs only for keys `fresh`
    /// does not carry. Deciding it eagerly here instead is what made the guard
    /// eat `[hooks]`, `[hotkeys]` and `[overlay.colors]` — sections `fresh`
    /// *does* carry, where the whole-table question never comes up.
    pub(crate) fn table_prunable(&self) -> bool {
        self.table_prunable
    }

    fn insert(&mut self, path: &[Seg]) {
        match path {
            // A bare index is never produced: the walk only reports leaf keys.
            [] | [Seg::Index(_)] => {}
            [Seg::Key(key)] => {
                self.leaves.insert(key.clone());
            }
            [Seg::Key(key), rest @ ..] => self.tables.entry(key.clone()).or_default().insert(rest),
            [Seg::Index(index), rest @ ..] => self.elements.entry(*index).or_default().insert(rest),
        }
    }

    /// Record, for every node the writer could keep as a *whole* table, whether
    /// removing that table changes how the file parses.
    ///
    /// `[asr] bogus = 1` is the case that forces this. Every leaf of `[asr]` is
    /// confirmed-unknown — pruning `bogus` leaves an empty table that still
    /// deserializes to a default `asr-sidecar` section — so the leaf rule alone
    /// keeps `[asr]` while the writer also inserts the canonical
    /// `[asr-sidecar]`. `asr` is a serde *alias* for that section, so the file
    /// then fails to deserialize with `duplicate field`, the daemon falls back
    /// to defaults, and the user's whole config is discarded: strictly worse
    /// than a missing warning. `[asr]` does not prune cleanly, so the
    /// flag says so and the writer drops it.
    ///
    /// This only *records* the answer; nothing is dropped here. Acting on it
    /// eagerly would delete the nodes for `[hooks]`, `[hotkeys]`, `[overlay]`
    /// and `[llm]` too, because those sections are all-optional structs whose
    /// removal also changes the parse (`Some(default)` becomes `None`) — and
    /// they are the exact typo'd sections this feature exists to protect. The
    /// difference the writer can see, and this module cannot, is whether the
    /// fresh serialization already carries the key: see
    /// [`PreservedKeys::table_prunable`].
    ///
    /// Costs one extra prune-and-reparse per fully-unknown table, and nothing
    /// at all for a config with no unknown keys.
    ///
    /// # The guard is safe by accident, not by construction
    ///
    /// The question it asks is "does deleting this whole table change the
    /// parse?", and it stands in for the one that actually matters: "is this
    /// table name a serde alias for a section the writer also emits?". Those
    /// two agree only because **every aliased section in the schema is an
    /// `Option<_>`** (`Config::local_whisper`, `Config::asr_sidecar`): deleting
    /// `[asr]` turns `Some(default)` into `None`, the parse changes, the guard
    /// says "not prunable", and the writer drops it instead of emitting it
    /// beside the canonical `[asr-sidecar]`.
    ///
    /// Add `#[serde(alias = ...)]` to a **non-`Option`** `#[serde(default)]`
    /// section and that stops holding. Deleting such a section reparses to the
    /// same default, so the guard calls it prunable, the writer keeps the
    /// aliased spelling *and* writes the canonical one, serde rejects the
    /// result with `duplicate field`, and the daemon falls back to defaults —
    /// the user's entire config, silently discarded. That is strictly worse
    /// than the key loss this module exists to prevent. Demonstrated by
    /// adding `alias = "in"` to the non-`Option` `Config::input`: `[in] bogus =
    /// 1` rewrites to a file holding both `[in]` and `[input]`.
    ///
    /// This is the same trap as the defaulted trait method in CLAUDE.md
    /// (`WindowTracker::get_focused_window_class`): a rule that happens to hold
    /// for every implementor today and fails silently for the next one. If you
    /// need such an alias, do not rely on this guard — decide alias-ness
    /// explicitly (compare the on-disk table name against the schema's alias
    /// list) rather than inferring it from a reparse.
    /// `every_serde_alias_names_an_optional_section` is the tripwire: it fails
    /// the moment an alias lands on a non-`Option` field.
    fn record_prunable_tables(
        &mut self,
        doc: &toml::Table,
        document: &toml::Table,
        known: &toml::Value,
        prefix: &[Seg],
    ) {
        for key in self.tables.keys().cloned().collect::<Vec<_>>() {
            let Some(child_doc) = doc.get(&key) else {
                continue;
            };
            let mut path = prefix.to_vec();
            path.push(Seg::Key(key.clone()));
            match child_doc {
                toml::Value::Table(child_doc) => {
                    // Confirm only what the writer could act on: a node that
                    // does not cover its table is never kept whole, so it never
                    // needs the flag and never pays for one.
                    let prunable = self
                        .tables
                        .get(&key)
                        .is_some_and(|child| child.covers(child_doc))
                        && key_is_ignored(document, known, &path);
                    if let Some(child) = self.tables.get_mut(&key) {
                        child.table_prunable = prunable;
                        // Descend even through a covered table: the writer asks
                        // the same question again for every sub-table inside a
                        // section it keeps (`[hooks.bogus]` under `[hooks]`).
                        child.record_prunable_tables(child_doc, document, known, &path);
                    }
                }
                // `[[llm_commands]]`: the array itself is always in `fresh`, so
                // only the tables *inside* its entries can be kept whole.
                toml::Value::Array(array) => {
                    if let Some(child) = self.tables.get_mut(&key) {
                        child.record_prunable_elements(array, document, known, &path);
                    }
                }
                _ => {}
            }
        }
    }

    /// [`Self::record_prunable_tables`] for the array-of-tables elements at
    /// this level, indexed by their **on-disk** position.
    fn record_prunable_elements(
        &mut self,
        array: &[toml::Value],
        document: &toml::Table,
        known: &toml::Value,
        prefix: &[Seg],
    ) {
        for index in self.elements.keys().copied().collect::<Vec<_>>() {
            let Some(toml::Value::Table(element_doc)) = array.get(index) else {
                continue;
            };
            let mut path = prefix.to_vec();
            path.push(Seg::Index(index));
            if let Some(child) = self.elements.get_mut(&index) {
                child.record_prunable_tables(element_doc, document, known, &path);
            }
        }
    }

    /// Whether every leaf of `doc` is named by this node — i.e. whether the
    /// writer would keep the whole table rather than individual keys inside it.
    ///
    /// A sub-table with *no leaves at all* (`t = {}`, `a = { b = {} }`, a bare
    /// `[bogus.emptysub]` header) satisfies that vacuously, and it has no node
    /// here — there was no leaf to build one from. Reading a missing node as
    /// "not covered" would let a single stray `{}` anywhere inside `[bogus]`
    /// delete the entire section, comments and real keys included. Hence
    /// [`has_no_leaves`] rather than `is_some_and`, and no `!doc.is_empty()`
    /// guard: an empty table covers nothing, which is not the same as failing
    /// to cover.
    fn covers(&self, doc: &toml::Table) -> bool {
        doc.iter().all(|(key, value)| match value {
            toml::Value::Table(inner) => match self.tables.get(key) {
                Some(child) => child.covers(inner),
                None => has_no_leaves(inner),
            },
            _ => self.leaves.contains(key),
        })
    }
}

/// Whether `doc` holds no leaf keys at all — only (possibly nested) empty
/// tables. "Every leaf of this subtree is confirmed-unknown" is then vacuously
/// true, so such a table must never veto its parent's preservation.
///
/// Mirrors [`collect_unknown_leaves`]: anything that is not a table is a leaf,
/// arrays included.
fn has_no_leaves(doc: &toml::Table) -> bool {
    doc.values().all(|value| match value {
        toml::Value::Table(inner) => has_no_leaves(inner),
        _ => false,
    })
}

/// Render a path as the dotted form shown to the user (`input.past`,
/// `llm_commands[0].bogus`).
fn render_path(path: &[Seg]) -> String {
    let mut rendered = String::new();
    for seg in path {
        match seg {
            Seg::Key(key) => {
                if !rendered.is_empty() {
                    rendered.push('.');
                }
                rendered.push_str(key);
            }
            Seg::Index(index) => rendered.push_str(&format!("[{index}]")),
        }
    }
    rendered
}

/// Whether the binary genuinely ignores the key at `path`, decided by removing
/// it and re-parsing.
///
/// The reserialize-and-diff prefilter cannot see `#[serde(alias = "...")]`:
/// serde accepts the alias but emits the *canonical* name, so every alias key
/// (`[hotkeys] read`, the `[local]` and `[asr]` sections) is absent from the
/// reserialized table and looks unknown while actually driving a field. Pruning
/// settles it — if the config is byte-identical without the key, nothing read
/// it; if it changes, or the pruned document no longer deserializes, the key
/// fed a field under a name serde accepts but does not emit. Do not "simplify"
/// this away: without it the daemon warns about working settings on every start.
fn key_is_ignored(document: &toml::Table, known: &toml::Value, path: &[Seg]) -> bool {
    let mut pruned = toml::Value::Table(document.clone());
    if !prune_path(&mut pruned, path) {
        // Unreachable — the path came from walking this same document. Keep the
        // prefilter's verdict rather than silently dropping the warning.
        return true;
    }
    let Ok(config) = pruned.try_into::<Config>() else {
        return false;
    };
    let Ok(reserialized) = toml::Value::try_from(&config) else {
        return false;
    };
    // Compare rendered forms rather than `==`: `toml::Value` equality is float
    // equality, so a single `nan` in the document would make every comparison
    // false and silence every warning for the whole file.
    format!("{reserialized:?}") == format!("{known:?}")
}

/// Remove the value at `path` from `value`. Returns whether anything was removed.
fn prune_path(value: &mut toml::Value, path: &[Seg]) -> bool {
    match path {
        [] => false,
        [Seg::Key(key)] => value
            .as_table_mut()
            .is_some_and(|table| table.remove(key).is_some()),
        [Seg::Index(index)] => match value.as_array_mut() {
            Some(array) if *index < array.len() => {
                array.remove(*index);
                true
            }
            _ => false,
        },
        [Seg::Key(key), rest @ ..] => value
            .as_table_mut()
            .and_then(|table| table.get_mut(key))
            .is_some_and(|inner| prune_path(inner, rest)),
        [Seg::Index(index), rest @ ..] => value
            .as_array_mut()
            .and_then(|array| array.get_mut(*index))
            .is_some_and(|inner| prune_path(inner, rest)),
    }
}

/// Collect every leaf key of `table` (below `prefix`) into `out`.
fn collect_unknown_leaves(table: &toml::Table, prefix: &[Seg], out: &mut Vec<Vec<Seg>>) {
    for (key, value) in table {
        let mut path = prefix.to_vec();
        path.push(Seg::Key(key.clone()));
        match value {
            toml::Value::Table(inner) => collect_unknown_leaves(inner, &path, out),
            _ => out.push(path),
        }
    }
}

/// Recursively compare a parsed document table against the reserialized
/// (schema-known) table, appending the paths of candidate unknown keys to `out`.
fn diff_config_tables(
    document: &toml::Table,
    known: &toml::Table,
    prefix: &[Seg],
    out: &mut Vec<Vec<Seg>>,
) {
    for (key, value) in document {
        let mut path = prefix.to_vec();
        path.push(Seg::Key(key.clone()));
        match known.get(key) {
            None => match value {
                // A whole section the schema dropped (e.g. an Option section
                // whose only keys are unknown): report each leaf, so the user
                // learns which key inside it is the typo.
                toml::Value::Table(inner) => collect_unknown_leaves(inner, &path, out),
                _ => out.push(path),
            },
            Some(toml::Value::Table(known_table)) => {
                if let toml::Value::Table(document_table) = value {
                    diff_config_tables(document_table, known_table, &path, out);
                }
            }
            Some(toml::Value::Array(known_array)) => {
                if let toml::Value::Array(document_array) = value {
                    for (index, item) in document_array.iter().enumerate() {
                        if let (
                            toml::Value::Table(document_table),
                            Some(toml::Value::Table(known_table)),
                        ) = (item, known_array.get(index))
                        {
                            let mut item_path = path.clone();
                            item_path.push(Seg::Index(index));
                            diff_config_tables(document_table, known_table, &item_path, out);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// What a `[general] backend` name is, for the two readers of
/// [`BACKEND_NAMES`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendNameKind {
    /// A backend that transcribes. These are the names the unknown-backend
    /// error advertises as "Valid options".
    Primary,
    /// An accepted second spelling of a primary — `local`, `asr`,
    /// `vibevoice`. [`Config::validate`] routes them, so every gate keyed on
    /// the backend string has to answer for them too, but they are not
    /// advertised: one name per backend in the error message.
    Alias,
    /// Parses and routes, then bails at transcription time with "not yet
    /// implemented" (`local-vosk`, `local-parakeet`). Named in the error only
    /// to say *not* to pick one, and never recommended by a warning — see
    /// `assert_no_stub_backend_advice`.
    Stub,
}

/// One `[general] backend` string [`Config::validate`] accepts.
struct BackendName {
    name: &'static str,
    kind: BackendNameKind,
    /// Whether a dictation goes to it as `[audio] upload_format` says: true
    /// exactly when its `transcribe` builds the request with
    /// `BatchUpload::prepare`, whose Ogg Opus body each such backend's own
    /// test pins. The streaming and local backends upload no file.
    takes_upload_format: bool,
}

/// Every `[general] backend` string [`Config::validate`] accepts, in the order
/// the unknown-backend error lists them.
///
/// One list, several readers, which is the point. `validate` rejects anything
/// not in here *before* the per-backend match, so a name absent from this
/// const cannot be selected at all however many match arms it grows; the
/// unknown-backend message is built from it, so the "Valid options" list
/// cannot drift from what is actually routed; and
/// `config_inert_prompt_gate_agrees_with_every_sends_prompt_impl` iterates it
/// to require a case per name, so a new backend whose `sends_prompt` is false
/// cannot reach a user without the inert-prompt gate being taught about it.
///
/// That chain is the whole reason this is a const rather than hand-kept
/// lists: a test that enumerates its own cases stays green when a promptless
/// backend is added to `validate` and `create_backend` but not to the gate.
const BACKEND_NAMES: &[BackendName] = &[
    BackendName {
        name: "deepgram",
        kind: BackendNameKind::Primary,
        takes_upload_format: true,
    },
    BackendName {
        name: "deepgram-streaming",
        kind: BackendNameKind::Primary,
        takes_upload_format: false,
    },
    BackendName {
        name: "groq",
        kind: BackendNameKind::Primary,
        takes_upload_format: true,
    },
    BackendName {
        name: "openai",
        kind: BackendNameKind::Primary,
        takes_upload_format: true,
    },
    BackendName {
        name: "openai-realtime",
        kind: BackendNameKind::Primary,
        takes_upload_format: false,
    },
    BackendName {
        name: "openai-compatible-realtime",
        kind: BackendNameKind::Primary,
        takes_upload_format: false,
    },
    BackendName {
        name: "local-whisper",
        kind: BackendNameKind::Primary,
        takes_upload_format: false,
    },
    BackendName {
        name: "local-transcribe",
        kind: BackendNameKind::Primary,
        takes_upload_format: false,
    },
    BackendName {
        name: "asr-sidecar",
        kind: BackendNameKind::Primary,
        takes_upload_format: true,
    },
    BackendName {
        name: "local",
        kind: BackendNameKind::Alias,
        takes_upload_format: false,
    },
    BackendName {
        name: "asr",
        kind: BackendNameKind::Alias,
        takes_upload_format: true,
    },
    BackendName {
        name: "vibevoice",
        kind: BackendNameKind::Alias,
        takes_upload_format: true,
    },
    BackendName {
        name: "local-vosk",
        kind: BackendNameKind::Stub,
        takes_upload_format: false,
    },
    BackendName {
        name: "local-parakeet",
        kind: BackendNameKind::Stub,
        takes_upload_format: false,
    },
];

/// Upper bound for `[recording] max_duration_minutes`: 36 hours, under the
/// ~37 h a 16 kHz mono 16-bit WAV can hold before its u32 size field wraps.
pub const MAX_RECORDING_DURATION_MINUTES: u32 = 2160;

/// The backends the recording feature can transcribe with, as named in messages.
#[cfg(feature = "recording")]
const RECORDING_BATCH_BACKENDS: &str =
    "groq, openai, deepgram, asr-sidecar, local-whisper, local-transcribe";

/// Backends that only stream live audio and cannot transcribe a recording.
#[cfg(feature = "recording")]
fn is_realtime_backend(backend: &str) -> bool {
    matches!(backend, "openai-realtime" | "openai-compatible-realtime")
}

/// Whether this build links a GPU backend, which `[local-transcribe] device
/// = "gpu"` needs: the engine is built with the same features.
const GPU_BUILD: bool = cfg!(any(
    feature = "vulkan",
    feature = "cuda",
    feature = "hipblas"
));

/// The file a `[local-transcribe] model` that is not a catalog id names: a
/// full path, `~` expanded, as the config screen takes it. `None` for
/// anything else: a mistyped id, or a relative path, which would depend on
/// the folder whisrsd started in.
fn transcribe_model_path(model: &str) -> Option<PathBuf> {
    let path = crate::agent::expand_tilde(model);
    path.is_absolute().then_some(path)
}

/// The catalog models that list `language`, in picker order; with
/// `vocabulary`, only those that take `[general] vocabulary` too. None for
/// `auto`.
fn transcribe_models_taking(language: &str, vocabulary: bool) -> Vec<&'static str> {
    TRANSCRIBE_MODELS
        .iter()
        .filter(|m| (m.vocabulary || !vocabulary) && m.lists_language(language))
        .map(|m| m.id)
        .collect()
}

/// What to do when a `local-transcribe` model does not take `language`:
/// the catalog models that do, or `local-whisper` when none does. The end
/// of [`Config::validate`]'s error, and of the backend's when a dictation
/// or a recording asks for such a language.
pub(crate) fn transcribe_language_way_out(language: &str) -> String {
    let takers = transcribe_models_taking(language, false);
    if takers.is_empty() {
        "No catalog model takes it: use backend = \"local-whisper\" for this language.".to_string()
    } else {
        format!(
            "Set [local-transcribe] model to {}, which {} it.",
            or_list(&takers),
            if takers.len() == 1 { "takes" } else { "take" }
        )
    }
}

/// `["a", "b", "c"]` as "a, b or c".
fn or_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [only] => only.to_string(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// The backends [`Config::validate`] routes, aliases and stubs left out, in
/// [`BACKEND_NAMES`] order: what a backend picker offers.
pub fn primary_backend_names() -> Vec<&'static str> {
    backend_names_of(BackendNameKind::Primary)
}

/// The names of every [`BACKEND_NAMES`] entry of one kind, in order.
fn backend_names_of(kind: BackendNameKind) -> Vec<&'static str> {
    BACKEND_NAMES
        .iter()
        .filter(|b| b.kind == kind)
        .map(|b| b.name)
        .collect()
}

/// Whether a dictation with `backend` goes up as `[audio] upload_format` says.
fn takes_upload_format(backend: &str) -> bool {
    BACKEND_NAMES
        .iter()
        .any(|b| b.name == backend && b.takes_upload_format)
}

/// What `[general] vocabulary` actually reaches on Deepgram, given the
/// `[deepgram] model` in this config and the terms in the list.
///
/// Deepgram is the one backend with a second hint channel — the vocabulary
/// rides as `keyterm` query params instead of in a prompt — which makes it the
/// one backend the other warnings in this file can send a user to. Both ways
/// that channel can be dead are in the user's own config rather than in
/// Deepgram: a pre-Nova-3 model rejects the parameter outright, and the
/// keyterm limits can drop every term of a list on a model that does take it.
/// A recommendation that ignores either one names a way out that does not
/// work, which is the one thing a warning here may never do.
///
/// Resolved by [`Config::deepgram_hint_channel`], read twice by
/// [`Config::inert_prompt_warnings`]: once to pick the Deepgram prompt
/// message, once to decide whether the Lemonade vocabulary message may offer
/// deepgram at all.
enum DeepgramHintChannel {
    /// The model takes `keyterm` and the configured terms reach the wire — or
    /// there are no terms yet, so terms added now would. Pointing a user here
    /// is real advice.
    Live,
    /// The model takes `keyterm`, but every configured term is dropped by the
    /// keyterm limits, so the channel carries nothing as configured. Carries
    /// the usable count, which is the number
    /// [`Config::deepgram_keyterm_warnings`] reports as "0 of N".
    NothingFits { usable: usize },
    /// The model rejects `keyterm` outright: it is a Nova-3/Flux feature and
    /// Deepgram answers 400 on anything older.
    Unsupported,
}

impl Config {
    /// Validate the configuration and return a list of warnings.
    ///
    /// Returns `Err` for fatal issues (e.g., no backend configured).
    /// Returns `Ok(warnings)` with non-fatal warnings.
    pub fn validate(&self) -> Result<Vec<ConfigWarning>, WhisrsError> {
        self.validate_with(MissingKey::Refuse)
    }

    /// [`Config::validate`] for a config about to be written: a cloud
    /// backend with no key in the file and none in this process's env is a
    /// warning, not a refusal. The daemon does not refuse it either: it
    /// logs it and reads `WHISRS_*_API_KEY` at transcription time, from its
    /// own environment, which a service gets from its unit or conf.d.
    pub fn validate_to_write(&self) -> Result<Vec<ConfigWarning>, WhisrsError> {
        self.validate_with(MissingKey::Warn)
    }

    fn validate_with(&self, keys: MissingKey) -> Result<Vec<ConfigWarning>, WhisrsError> {
        let mut warnings = Vec::new();
        let backend = self.general.backend.as_str();

        // Routability is decided here, off [`BACKEND_NAMES`], and not by the
        // arms below. A backend that grows a match arm without an entry in
        // that const is rejected as unknown, which is what makes the const the
        // single place a new backend has to be registered — and therefore what
        // makes the inert-prompt gate test, which iterates the same const, an
        // actual totality check rather than a hand-kept list that agrees with
        // another hand-kept list.
        if !BACKEND_NAMES.iter().any(|b| b.name == backend) {
            return Err(WhisrsError::Config(format!(
                "Unknown backend '{backend}'. Valid options: {}. ({} are also \
                 accepted here but are not implemented yet — they fail at \
                 transcription time, so do not pick one to get out of this error.)",
                backend_names_of(BackendNameKind::Primary).join(", "),
                backend_names_of(BackendNameKind::Stub).join(" and ")
            )));
        }

        match backend {
            "deepgram" | "deepgram-streaming" => {
                let has_config_key = self
                    .deepgram
                    .as_ref()
                    .map(|d| !d.api_key.is_empty())
                    .unwrap_or(false);
                let has_env_key = std::env::var("WHISRS_DEEPGRAM_API_KEY")
                    .map(|k| !k.is_empty())
                    .unwrap_or(false);
                if !has_config_key && !has_env_key {
                    keys.missing(
                        &mut warnings,
                        "WHISRS_DEEPGRAM_API_KEY",
                        "Deepgram backend selected but no API key configured.\n\
                         Set WHISRS_DEEPGRAM_API_KEY or add [deepgram] api_key to config.toml.\n\
                         Run 'whisrs setup' to get started.",
                    )?;
                }
            }
            "groq" => {
                let has_config_key = self
                    .groq
                    .as_ref()
                    .map(|g| !g.api_key.is_empty())
                    .unwrap_or(false);
                let has_env_key = std::env::var("WHISRS_GROQ_API_KEY")
                    .map(|k| !k.is_empty())
                    .unwrap_or(false);
                if !has_config_key && !has_env_key {
                    keys.missing(
                        &mut warnings,
                        "WHISRS_GROQ_API_KEY",
                        "Groq backend selected but no API key configured.\n\
                         Set WHISRS_GROQ_API_KEY or add [groq] api_key to config.toml.\n\
                         Run 'whisrs setup' to get started.",
                    )?;
                }
            }
            "openai" | "openai-realtime" => {
                let has_config_key = self
                    .openai
                    .as_ref()
                    .map(|o| !o.api_key.is_empty())
                    .unwrap_or(false);
                let has_env_key = std::env::var("WHISRS_OPENAI_API_KEY")
                    .map(|k| !k.is_empty())
                    .unwrap_or(false);
                if !has_config_key && !has_env_key {
                    keys.missing(
                        &mut warnings,
                        "WHISRS_OPENAI_API_KEY",
                        "OpenAI backend selected but no API key configured.\n\
                         Set WHISRS_OPENAI_API_KEY or add [openai] api_key to config.toml.\n\
                         Run 'whisrs setup' to get started.",
                    )?;
                }
            }
            "local-whisper" | "local" => {
                let model_path = self
                    .local_whisper
                    .as_ref()
                    .map(|l| l.model_path.clone())
                    .unwrap_or_else(default_whisper_model_path);
                if !std::path::Path::new(&model_path).exists() {
                    warnings.push(ConfigWarning {
                        message: format!(
                            "Local whisper backend selected but model file not found: {model_path}\n\
                             Run 'whisrs setup' to download a model."
                        ),
                    });
                }
            }
            "local-transcribe" => warnings.extend(self.validate_local_transcribe()?),
            "local-vosk" => {
                let model_path = self
                    .local_vosk
                    .as_ref()
                    .map(|l| l.model_path.clone())
                    .unwrap_or_default();
                if model_path.is_empty() || !std::path::Path::new(&model_path).exists() {
                    warnings.push(ConfigWarning {
                        message: "Vosk backend selected but model directory not found.\n\
                             Run 'whisrs setup' to download a model."
                            .to_string(),
                    });
                }
            }
            "local-parakeet" => {
                let model_path = self
                    .local_parakeet
                    .as_ref()
                    .map(|l| l.model_path.clone())
                    .unwrap_or_default();
                if model_path.is_empty() || !std::path::Path::new(&model_path).exists() {
                    warnings.push(ConfigWarning {
                        message: "Parakeet backend selected but model directory not found.\n\
                             Run 'whisrs setup' to download a model."
                            .to_string(),
                    });
                }
            }
            "asr-sidecar" | "asr" | "vibevoice" => {
                let url = self
                    .asr_sidecar
                    .as_ref()
                    .map(|v| v.url.trim())
                    .unwrap_or("");
                if url.is_empty() {
                    return Err(WhisrsError::Config(
                        "ASR sidecar backend selected but no sidecar URL configured.\n\
                         Add [asr-sidecar] url to config.toml."
                            .to_string(),
                    ));
                }
            }
            "openai-compatible-realtime" => {
                let config = self.openai_compatible_realtime.as_ref().ok_or_else(|| {
                    WhisrsError::Config(
                        "OpenAI-compatible realtime backend selected but no config section found.\n\
                         Add [openai-compatible-realtime] to config.toml."
                            .to_string(),
                    )
                })?;

                let url = config.url.trim();
                if url.is_empty() {
                    return Err(WhisrsError::Config(
                        "OpenAI-compatible realtime backend selected but no WebSocket URL configured.\n\
                         Add [openai-compatible-realtime] url to config.toml."
                            .to_string(),
                    ));
                }

                let parsed_url = reqwest::Url::parse(url).map_err(|e| {
                    WhisrsError::Config(format!("OpenAI-compatible realtime URL is invalid: {e}"))
                })?;
                match parsed_url.scheme() {
                    "ws" | "wss" => {}
                    scheme => {
                        return Err(WhisrsError::Config(format!(
                            "OpenAI-compatible realtime URL must use ws:// or wss://, got {scheme}://"
                        )));
                    }
                }

                if config.model.trim().is_empty() {
                    return Err(WhisrsError::Config(
                        "OpenAI-compatible realtime backend selected but model is empty.\n\
                         Set [openai-compatible-realtime] model in config.toml."
                            .to_string(),
                    ));
                }

                OpenAiRealtimeProfile::parse(config.profile.trim()).map_err(|e| {
                    WhisrsError::Config(format!(
                        "OpenAI-compatible realtime profile is invalid: {e}"
                    ))
                })?;
                if !matches!(config.profile.trim(), "lemonade" | "llamacpp") {
                    return Err(WhisrsError::Config(
                        "OpenAI-compatible realtime backend supports only the 'lemonade' and 'llamacpp' profiles."
                            .to_string(),
                    ));
                }

                TurnDetectionMode::parse(config.turn_detection.trim()).map_err(|e| {
                    WhisrsError::Config(format!(
                        "OpenAI-compatible realtime turn detection is invalid: {e}"
                    ))
                })?;
            }
            // Unreachable for an unknown name: the [`BACKEND_NAMES`] check
            // above has already returned. A name that is in the const but has
            // no arm here simply has no config prerequisites to check — the
            // aliases fall through to their primary's arm above, so this is
            // the empty case, not a silent skip of a check that exists.
            _ => {}
        }

        if let Some(overlay) = &self.overlay {
            if OverlayPosition::parse(&overlay.position).is_none() {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[overlay] position = {:?} is not a known position, using \
                         \"bottom-center\". Use one of: bottom-left, bottom-center, \
                         bottom-right, top-left, top-center, top-right.",
                        overlay.position
                    ),
                });
            }
        }

        if let Some(agent_overlay) = &self.agent_overlay {
            if AgentOverlayStyle::parse(&agent_overlay.style).is_none() {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[agent_overlay] style = {:?} is not a known style, using \"{}\". Use \
                         orb or face.",
                        agent_overlay.style,
                        AgentOverlayStyle::default().as_str()
                    ),
                });
            }
            if AgentOverlayCorner::parse(&agent_overlay.corner).is_none() {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[agent_overlay] corner = {:?} is not a screen corner, using \"{}\". \
                         Use one of: bottom-right, bottom-left, top-right, top-left.",
                        agent_overlay.corner,
                        AgentOverlayCorner::default().as_str()
                    ),
                });
            }
        }

        if parse_vad(&self.audio.vad).is_none() {
            warnings.push(ConfigWarning {
                message: format!(
                    "[audio] vad = {:?} is not a known speech detector, using \"{}\". Use \
                     earshot or rms.",
                    self.audio.vad,
                    vad_name(Vad::default())
                ),
            });
        }

        match parse_upload_format(&self.audio.upload_format) {
            None => warnings.push(ConfigWarning {
                message: format!(
                    "[audio] upload_format = {:?} is not a known format, using \"wav\". Use \
                     wav or opus.",
                    self.audio.upload_format
                ),
            }),
            Some(UploadCodec::Opus) if !cfg!(feature = "opus") => warnings.push(ConfigWarning {
                message: "[audio] upload_format = \"opus\", but this whisrs was built without \
                          the opus feature, so dictation is sent as WAV"
                    .to_string(),
            }),
            Some(UploadCodec::Opus) if !takes_upload_format(backend) => {
                let takers: Vec<_> = BACKEND_NAMES
                    .iter()
                    .filter(|b| b.kind == BackendNameKind::Primary && b.takes_upload_format)
                    .map(|b| b.name)
                    .collect();
                warnings.push(ConfigWarning {
                    message: format!(
                        "[audio] upload_format = \"opus\" does nothing with backend = \
                         \"{backend}\", which uploads no audio file. It applies to {}.",
                        takers.join(", ")
                    ),
                });
            }
            Some(_) => {}
        }

        if self.general.silence_timeout_ms == 0 {
            warnings.push(ConfigWarning {
                message: "[general] silence_timeout_ms is 0, so auto-stop is off: dictation, \
                          command mode, [[llm_commands]] and agent turns stop only on a second \
                          press"
                    .to_string(),
            });
        }

        warnings.extend(self.deepgram_keyterm_warnings(backend));
        warnings.extend(self.deepgram_paragraphs_warning(backend));
        warnings.extend(self.inert_prompt_warnings(backend));
        warnings.extend(self.validate_asr_sidecar()?);
        warnings.extend(self.openai_model_warnings(backend));
        warnings.extend(self.openai_languages_warnings(backend));

        // `[input] clipboard_only` is the terminal form of copy-to-clipboard:
        // nothing is ever injected, so both of the injection-shaping keys
        // below are accepted and then ignored. A key that parses fine and
        // silently does nothing is the failure mode this project warns about
        // at load time rather than leaving to be discovered in the journal.
        if self.input.clipboard_only && self.input.paste {
            warnings.push(ConfigWarning {
                message: "[input] paste = true is ignored while clipboard_only = true: \
                          copy-only mode never injects, so there is no paste to perform. \
                          Set clipboard_only = false to paste at the cursor again."
                    .to_string(),
            });
        }

        if self.input.clipboard_only && self.input.clipboard_fallback {
            warnings.push(ConfigWarning {
                message: "[input] clipboard_fallback = true is ignored while \
                          clipboard_only = true: the fallback copies the text *in addition* \
                          to injecting it, and copy-only mode already copies it and never \
                          injects. Set clipboard_only = false to get injection plus the \
                          clipboard copy."
                    .to_string(),
            });
        }

        // Toggle-path LLM post-processing. Same shape as the
        // llm_commands block below — missing [llm] section, empty instruction,
        // streaming backend — but the failure modes differ, so the wording
        // does too.
        if self.general.llm_post_process {
            if self.llm.is_none() {
                warnings.push(ConfigWarning {
                    message: "[general] llm_post_process = true but no [llm] section — add \
                              [llm] api_key (or set WHISRS_OPENAI_API_KEY / \
                              WHISRS_GROQ_API_KEY) or every dictation will fall back to the \
                              raw transcript"
                        .to_string(),
                });
            }

            if self.general.llm_instruction.trim().is_empty() {
                warnings.push(ConfigWarning {
                    message: "[general] llm_post_process = true but llm_instruction is empty \
                              — there is nothing to apply, so dictation is typed unmodified"
                        .to_string(),
                });
            }

            // Streaming skips the batch rewrite even if delivery waits for
            // the stop. Only suggest batch backends that can transcribe.
            if self.dictation_streams(backend) {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[general] llm_post_process = true does not apply to dictation with \
                         backend = \"{backend}\". Streaming skips the rewrite. Switch to \
                         a batch backend (deepgram, groq, openai, asr-sidecar) or use an \
                         [[llm_commands]] hotkey, which works whatever the backend.{}",
                        Self::local_whisper_batch_hint(backend)
                    ),
                });
            }
        }

        if !self.llm_commands.is_empty() {
            if self.llm.is_none() {
                warnings.push(ConfigWarning {
                    message: "llm_commands configured but no [llm] section — add [llm] api_key \
                              (or set WHISRS_OPENAI_API_KEY / WHISRS_GROQ_API_KEY) or these \
                              hotkeys will fail at runtime"
                        .to_string(),
                });
            }

            // The llm-command path always transcribes the recorded instruction
            // with a single batch `transcribe()` call, even when the dictation
            // backend streams: deepgram-streaming and both realtime backends
            // push the whole WAV through their websocket in one shot. Not a
            // failure — the transcript still comes back — but none of the
            // streaming behavior the user configured applies. (local-whisper
            // and local-transcribe are excluded: their `transcribe()` is a real
            // batch path.)
            if matches!(
                backend,
                "deepgram-streaming" | "openai-realtime" | "openai-compatible-realtime"
            ) {
                warnings.push(ConfigWarning {
                    message: format!(
                        "llm_commands run one-shot with backend = \"{backend}\": the \
                         llm-command path pushes the whole recording through a single batch \
                         transcription call, so the streaming behavior this backend is \
                         configured for does not apply to these hotkeys. They still work — \
                         the transcript just arrives in one round trip after recording \
                         stops. Dictation (toggle) streams as configured."
                    ),
                });
            }

            let mut seen_names = std::collections::HashSet::new();
            for entry in &self.llm_commands {
                if entry.name.trim().is_empty() {
                    warnings.push(ConfigWarning {
                        message: "llm_commands entry has an empty name".to_string(),
                    });
                } else if !seen_names.insert(entry.name.clone()) {
                    warnings.push(ConfigWarning {
                        message: format!("llm_commands has a duplicate name: '{}'", entry.name),
                    });
                }
                if entry.hotkey.trim().is_empty() {
                    warnings.push(ConfigWarning {
                        message: format!("llm_commands '{}' has an empty hotkey", entry.name),
                    });
                } else if let Err(e) = hotkey::parse_hotkey(&entry.hotkey) {
                    warnings.push(ConfigWarning {
                        message: format!(
                            "llm_commands '{}' has an invalid hotkey '{}': {e}",
                            entry.name, entry.hotkey
                        ),
                    });
                }
                if let Some(set_hotkey) = &entry.set_hotkey {
                    if let Err(e) = hotkey::parse_hotkey(set_hotkey) {
                        warnings.push(ConfigWarning {
                            message: format!(
                                "llm_commands '{}' has an invalid set_hotkey '{}': {e}",
                                entry.name, set_hotkey
                            ),
                        });
                    } else if *set_hotkey == entry.hotkey {
                        warnings.push(ConfigWarning {
                            message: format!(
                                "llm_commands '{}' has set_hotkey equal to hotkey '{}' — one \
                                 press can't both run and reprogram",
                                entry.name, entry.hotkey
                            ),
                        });
                    }
                }
                if entry.instruction.trim().is_empty() {
                    warnings.push(ConfigWarning {
                        message: format!("llm_commands '{}' has an empty instruction", entry.name),
                    });
                }
            }
        }

        warnings.extend(self.validate_recording()?);

        // [[agents]]: the same resolution the daemon runs, so a warned-about
        // entry is exactly one the daemon skips.
        let (agents, agent_warnings) = crate::agent::resolve_agents(&self.agents);
        warnings.extend(
            agent_warnings
                .into_iter()
                .map(|message| ConfigWarning { message }),
        );
        if !agents.is_empty() {
            let tts_on = self.tts.as_ref().is_some_and(|t| t.enabled);
            if !tts_on {
                warnings.push(ConfigWarning {
                    message: if self.general.notify {
                        "[[agents]] are configured but [tts] is not enabled, so agent \
                         replies arrive as notifications only. Set [tts] enabled = true to \
                         hear them."
                            .to_string()
                    } else {
                        "[[agents]] are configured but [tts] is not enabled and [general] \
                         notify = false, so agent replies are neither spoken nor shown. Set \
                         [tts] enabled = true to hear them."
                            .to_string()
                    },
                });
            }
        }
        if let Some(tts) = &self.tts {
            if tts.enabled && tts.backend == "openai" {
                warnings.push(ConfigWarning {
                    message: tts.openai_retirement_message(),
                });
            }
            for (key, value, effective, range) in [
                ("speed", tts.speed, tts.playback_speed(), "0.5 to 2.0"),
                ("volume", tts.volume, tts.playback_volume(), "0.0 to 1.0"),
            ] {
                if value != effective {
                    warnings.push(ConfigWarning {
                        message: format!(
                            "[tts] {key} = {value} is outside {range}. Using {effective:.1}."
                        ),
                    });
                }
            }
        }

        // Duplicate-binding detection across [hotkeys], llm_commands and
        // agents. The
        // listener dispatches every action whose binding matches, with no
        // early exit, so a shared combo silently fires multiple commands and
        // the loser's error is never seen. Compare parsed bindings (sorted
        // modifier set + trigger key) rather than raw strings, so
        // "shift+super+t" collides with "Super+Shift+T".
        let mut binding_sources: Vec<(String, &str)> = Vec::new();
        if let Some(hotkeys) = &self.hotkeys {
            for (label, value) in [
                ("[hotkeys] toggle", &hotkeys.toggle),
                ("[hotkeys] cancel", &hotkeys.cancel),
                ("[hotkeys] command", &hotkeys.command),
                ("[hotkeys] speak", &hotkeys.speak),
                // Not bound in a build without the feature, so it collides
                // with nothing there.
                #[cfg(feature = "recording")]
                ("[hotkeys] recording", &hotkeys.recording),
                ("[hotkeys] next_profile", &hotkeys.next_profile),
                ("[hotkeys] hold", &hotkeys.hold),
            ] {
                if let Some(spec) = value {
                    binding_sources.push((label.to_string(), spec.as_str()));
                }
            }
        }
        for entry in &self.llm_commands {
            binding_sources.push((
                format!("llm_commands '{}' hotkey", entry.name),
                entry.hotkey.as_str(),
            ));
            if let Some(set_hotkey) = &entry.set_hotkey {
                // A set_hotkey textually equal to its own hotkey already got
                // the dedicated warning above; skip it here so the same
                // mistake is not reported twice. A collision with any third
                // binding is still reported through the hotkey itself.
                if *set_hotkey != entry.hotkey {
                    binding_sources.push((
                        format!("llm_commands '{}' set_hotkey", entry.name),
                        set_hotkey.as_str(),
                    ));
                }
            }
        }
        for agent in &agents {
            for (key, spec) in [
                ("hotkey", &agent.hotkey),
                ("new_session_hotkey", &agent.new_session_hotkey),
            ] {
                if let Some(spec) = spec {
                    binding_sources.push((format!("agents '{}' {key}", agent.name), spec.as_str()));
                }
            }
        }
        let mut seen_bindings: std::collections::HashMap<(Vec<u16>, u16), (String, String)> =
            std::collections::HashMap::new();
        for (source, spec) in binding_sources {
            // Unset or empty bindings never fire, so they must not collide
            // with each other; empty llm_commands hotkeys warn above.
            if spec.trim().is_empty() {
                continue;
            }
            // Invalid specs warn above (llm_commands) or are rejected by the
            // listener at startup; either way they never fire.
            let Ok(parsed) = hotkey::parse_hotkey(spec) else {
                continue;
            };
            let mut modifiers: Vec<u16> = parsed.modifiers.iter().map(|k| k.code()).collect();
            modifiers.sort_unstable();
            modifiers.dedup();
            let canonical = (modifiers, parsed.trigger.code());
            if let Some((first_source, first_spec)) = seen_bindings.get(&canonical) {
                warnings.push(ConfigWarning {
                    message: format!(
                        "duplicate hotkey binding: {first_source} ('{first_spec}') and \
                         {source} ('{spec}') use the same combo — one press fires both \
                         actions; rebind one of them"
                    ),
                });
            } else {
                seen_bindings.insert(canonical, (source, spec.to_string()));
            }
        }

        warnings.extend(self.replacement_warnings());

        Ok(warnings)
    }

    /// Load-time warnings about `[replacements]`: a table that will not
    /// compile (caught here rather than after the first transcription), blank
    /// keys (never match), keys with a hyphen at either end (it is dropped)
    /// and keys that differ only in case or spacing (only one of them wins).
    fn replacement_warnings(&self) -> Vec<ConfigWarning> {
        let mut warnings = Vec::new();
        if let Err(e) = crate::replacements::Replacer::new(&self.replacements) {
            warnings.push(ConfigWarning {
                message: format!(
                    "[replacements] could not be compiled, so dictation and recording \
                     transcription will fail: {e}"
                ),
            });
        }
        let mut seen: BTreeMap<String, &str> = BTreeMap::new();
        for key in self.replacements.keys() {
            let norm = crate::replacements::normalize(key);
            if norm.is_empty() {
                warnings.push(ConfigWarning {
                    message: format!("[replacements] key {key:?} is blank and never matches"),
                });
                continue;
            }
            let trimmed = key.trim();
            if trimmed.starts_with('-') || trimmed.ends_with('-') {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[replacements] key {key:?}: a hyphen at the start or end is \
                         ignored, so it matches {norm:?}"
                    ),
                });
            }
            if let Some(first) = seen.insert(norm, key) {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[replacements] keys {first:?} and {key:?} match the same text \
                         (matching ignores case and spacing), so only {key:?} is used"
                    ),
                });
            }
        }
        warnings
    }

    /// Checks for the recording feature (`[recording]` and `[hotkeys] recording`).
    ///
    /// Skipped entirely when neither is set: the recording feature is opt-in, so a
    /// dictation-only config must not get warnings about a feature it never
    /// uses (an `openai-realtime` dictation user would otherwise be told on
    /// every start that recordings cannot use their backend). When it is in
    /// use, only values the user wrote are errors; a problem inherited from
    /// `[general] backend` is a warning, because dictation with that backend
    /// is fine and must keep starting. The recording itself then fails at
    /// processing time with the audio kept for `whisrs recording retry`.
    #[cfg(feature = "recording")]
    fn validate_recording(&self) -> Result<Vec<ConfigWarning>, WhisrsError> {
        let mut warnings = Vec::new();
        if self.recording.is_none() && !self.recording_hotkey_set() {
            return Ok(warnings);
        }
        let recording = RecordingConfig::effective(self);

        // The WAV header stores the data size as a u32, which caps a 16 kHz
        // mono 16-bit track at about 37 hours. 2160 minutes (36 h) stays
        // under that with room to spare.
        if !(1..=MAX_RECORDING_DURATION_MINUTES).contains(&recording.max_duration_minutes) {
            return Err(WhisrsError::Config(format!(
                "[recording] max_duration_minutes = {} is out of range: use 1 to \
                 {MAX_RECORDING_DURATION_MINUTES} (36 hours, the most a WAV track can hold).",
                recording.max_duration_minutes
            )));
        }

        // The rule `-l` follows; `auto` is valid.
        for (key, value, fallback) in [
            ("language", &recording.language, "[general] language"),
            (
                "mic_language",
                &recording.mic_language,
                "[recording] language",
            ),
            (
                "system_language",
                &recording.system_language,
                "[recording] language",
            ),
        ] {
            let Some(value) = value.as_deref() else {
                continue;
            };
            if validate_language_override(value).is_err() {
                return Err(WhisrsError::Config(format!(
                    "[recording] {key} = \"{value}\" is not a language. Use an ISO 639 code \
                     like \"de\", optionally with a region (\"en-US\"), or \"auto\"; or remove \
                     the key to use {fallback}."
                )));
            }
        }

        match recording.backend.as_deref().map(str::trim) {
            Some(backend) => {
                let Some(entry) = BACKEND_NAMES.iter().find(|b| b.name == backend) else {
                    return Err(WhisrsError::Config(format!(
                        "[recording] backend = \"{backend}\" is not a backend. Use one of: \
                         {RECORDING_BATCH_BACKENDS}, or remove the key to use [general] backend."
                    )));
                };
                if entry.kind == BackendNameKind::Stub {
                    return Err(WhisrsError::Config(format!(
                        "[recording] backend = \"{backend}\" is not implemented yet. Use one \
                         of: {RECORDING_BATCH_BACKENDS}."
                    )));
                }
                if is_realtime_backend(backend) {
                    return Err(WhisrsError::Config(format!(
                        "[recording] backend = \"{backend}\" cannot transcribe recordings: \
                         realtime backends only stream live audio, and a recording is \
                         transcribed from its audio files after it ends. Use a batch backend: \
                         {RECORDING_BATCH_BACKENDS} (deepgram-streaming also works and uses \
                         Deepgram's REST API for recordings)."
                    )));
                }
                if let Some(message) = self.recording_backend_credential_gap(backend) {
                    warnings.push(ConfigWarning { message });
                }
            }
            None => {
                let backend = self.general.backend.as_str();
                if is_realtime_backend(backend) {
                    warnings.push(ConfigWarning {
                        message: format!(
                            "The recording feature uses [general] backend = \"{backend}\", \
                             which cannot transcribe recordings (realtime backends only stream \
                             live audio). Recordings still capture audio, but processing fails \
                             until you set [recording] backend to a batch backend: \
                             {RECORDING_BATCH_BACKENDS}. Failed recordings keep their audio, so \
                             `whisrs recording retry` works after the fix."
                        ),
                    });
                }
            }
        }

        // The diarization sidecar: a URL it can post to, a mode that has
        // one, and a number of voices in range.
        if let Some(url) = recording.diarization_url() {
            let parsed = reqwest::Url::parse(url).map_err(|e| {
                WhisrsError::Config(format!(
                    "[recording] diarization_url = \"{url}\" is not a URL: {e}"
                ))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(WhisrsError::Config(format!(
                    "[recording] diarization_url must use http:// or https://, got {}://",
                    parsed.scheme()
                )));
            }
        } else if recording.diarization == DiarizationMode::Sidecar {
            return Err(WhisrsError::Config(
                "[recording] diarization = \"sidecar\" needs diarization_url: the address of \
                 the diarization sidecar, e.g. \"http://127.0.0.1:8770/diarize\"."
                    .to_string(),
            ));
        }
        if recording.num_speakers > crate::recording::NUM_SPEAKERS_MAX {
            return Err(WhisrsError::Config(format!(
                "[recording] num_speakers = {} is out of range: use 0 (let the sidecar decide) \
                 to {}.",
                recording.num_speakers,
                crate::recording::NUM_SPEAKERS_MAX
            )));
        }

        // Speaker separation by the backend needs a backend that labels
        // speakers; otherwise each track stays one speaker, as with "off".
        if recording.diarization == DiarizationMode::Backend {
            if let Ok(backend) = crate::transcription::factory::recording_backend_name(self) {
                if crate::recording::speakers::backend_speakers(&backend, self).is_none() {
                    let deepgram = matches!(
                        crate::transcription::factory::canonical_backend_name(&backend),
                        "deepgram" | "deepgram-streaming"
                    );
                    let message = if deepgram {
                        format!(
                            "[recording] diarization = \"backend\", but [deepgram] model = \
                             \"{}\" is one of Deepgram's Whisper models, which do not tell \
                             voices apart, so each track stays one speaker. Use a Nova model, \
                             or remove the key.",
                            self.deepgram_model()
                        )
                    } else {
                        format!(
                            "[recording] diarization = \"backend\", but the {backend} backend \
                             does not tell voices apart, so each track stays one speaker. Use \
                             a backend that does, or remove the key."
                        )
                    };
                    warnings.push(ConfigWarning { message });
                }
            }
        }

        // Naming speakers with the LLM needs the LLM.
        if recording.name_speakers && self.llm.is_none() {
            warnings.push(ConfigWarning {
                message: "[recording] name_speakers = true but there is no [llm] section, so \
                          the LLM names no speakers (each recording notes why). Add [llm] \
                          api_key, model and api_url, as for command mode, or remove the key."
                    .to_string(),
            });
        }

        // So does summarizing them.
        if recording.summary && self.llm.is_none() {
            warnings.push(ConfigWarning {
                message: "[recording] summary = true but there is no [llm] section, so \
                          recordings get no summary (each one notes why). Add [llm] api_key, \
                          model and api_url, as for command mode, or remove the key."
                    .to_string(),
            });
        }

        // Device sanity. Only an explicit system source can be wrong here:
        // unset or "default" resolves to the default sink's monitor at start.
        let mic = recording
            .mic_device
            .as_deref()
            .unwrap_or(self.audio.device.as_str())
            .trim();
        if let Some(system) = recording.system_device.as_deref().map(str::trim) {
            let is_preset = system.is_empty() || system == "default" || system == "none";
            if !is_preset && system == mic {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[recording] system_device and the recording microphone are both \
                         \"{system}\": both tracks would record the same source, so every \
                         line would appear twice. Point system_device at a monitor source \
                         (or remove it to use the default monitor)."
                    ),
                });
            } else if !is_preset && !system.ends_with(".monitor") {
                warnings.push(ConfigWarning {
                    message: format!(
                        "[recording] system_device = \"{system}\" does not end in \
                         \".monitor\", so it is probably a microphone rather than the audio \
                         you hear. Run `pactl list short sources` to find the monitor of your \
                         output device, or remove the key to use the default monitor."
                    ),
                });
            }
        }

        Ok(warnings)
    }

    /// The check for a build without the `recording` feature: one warning
    /// when the config asks for recordings anyway, with a `[recording]`
    /// section that differs from the defaults or a `[hotkeys] recording`
    /// binding, since this build ignores both. `Config` still parses them,
    /// so the unknown-key warning stays quiet and this is the only word
    /// about it. An absent or default section asks for nothing, and no
    /// value in it is checked: none is used.
    #[cfg(not(feature = "recording"))]
    fn validate_recording(&self) -> Result<Vec<ConfigWarning>, WhisrsError> {
        let section = self
            .recording
            .as_ref()
            .is_some_and(|r| *r != RecordingConfig::default());
        let ignored = match (section, self.recording_hotkey_set()) {
            (false, false) => return Ok(Vec::new()),
            (true, false) => "[recording] is",
            (false, true) => "[hotkeys] recording is",
            (true, true) => "[recording] and [hotkeys] recording are",
        };
        Ok(vec![ConfigWarning {
            message: format!(
                "this whisrs was built without the recording feature, so {ignored} ignored"
            ),
        }])
    }

    /// Whether `[hotkeys] recording` binds a key. Blank is unset.
    fn recording_hotkey_set(&self) -> bool {
        self.hotkeys
            .as_ref()
            .and_then(|h| h.recording.as_deref())
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Why an explicit `[recording] backend` will fail for lack of credentials,
    /// if it will. Only checked when it differs from `[general] backend`,
    /// whose own credentials `validate` already requires.
    #[cfg(feature = "recording")]
    fn recording_backend_credential_gap(&self, backend: &str) -> Option<String> {
        if backend == self.general.backend {
            return None;
        }
        let key_missing = |config_key: Option<&str>, env: &str| {
            let has_config = config_key.is_some_and(|k| !k.is_empty());
            let has_env = std::env::var(env).map(|k| !k.is_empty()).unwrap_or(false);
            !has_config && !has_env
        };
        let missing = match backend {
            "deepgram" | "deepgram-streaming" => key_missing(
                self.deepgram.as_ref().map(|d| d.api_key.as_str()),
                "WHISRS_DEEPGRAM_API_KEY",
            )
            .then_some("[deepgram] api_key (or WHISRS_DEEPGRAM_API_KEY)"),
            "groq" => key_missing(
                self.groq.as_ref().map(|g| g.api_key.as_str()),
                "WHISRS_GROQ_API_KEY",
            )
            .then_some("[groq] api_key (or WHISRS_GROQ_API_KEY)"),
            "openai" => key_missing(
                self.openai.as_ref().map(|o| o.api_key.as_str()),
                "WHISRS_OPENAI_API_KEY",
            )
            .then_some("[openai] api_key (or WHISRS_OPENAI_API_KEY)"),
            "asr-sidecar" | "asr" | "vibevoice" => self
                .asr_sidecar
                .as_ref()
                .is_none_or(|a| a.url.trim().is_empty())
                .then_some("[asr-sidecar] url"),
            "local-whisper" | "local" => {
                let model_path = self
                    .local_whisper
                    .as_ref()
                    .map(|l| l.model_path.clone())
                    .unwrap_or_else(default_whisper_model_path);
                (!std::path::Path::new(&model_path).exists())
                    .then_some("a whisper model file (run 'whisrs setup' to download one)")
            }
            "local-transcribe" => {
                let section = self.local_transcribe.clone().unwrap_or_default();
                if let Some(why) = section.model_refusal() {
                    return Some(format!(
                        "[recording] backend = \"{backend}\" cannot transcribe: {why} Recordings \
                         will capture audio but fail to transcribe until it is fixed."
                    ));
                }
                match self.local_transcribe_model() {
                    Some(file) => (!file.path.exists()).then_some(
                        "a local-transcribe model file (run 'whisrs setup' to download one)",
                    ),
                    None => Some("a [local-transcribe] model that takes [general] language"),
                }
            }
            _ => None,
        }?;
        Some(format!(
            "[recording] backend = \"{backend}\" needs {missing}; recordings will capture audio \
             but fail to transcribe until it is set."
        ))
    }

    /// The Deepgram model this config will actually transcribe with.
    ///
    /// `[deepgram]` is an optional section: a config that names the backend but
    /// omits the section still gets the section's own serde default. Resolving
    /// through [`default_deepgram_model`] rather than repeating the string
    /// keeps the keyterm gate below in step with that default — a literal copy
    /// rots silently the day the default moves.
    ///
    /// `pub`, not private, because the model that actually goes on the wire is
    /// resolved by the daemon's `get_model_for_backend`, and the daemon is a
    /// separate binary crate. A literal of its own there would be unpinned:
    /// flipping it would leave the test suite green while every request 400s
    /// with `validate` silent, because the gate here would inspect a different
    /// string than the wire uses. One function, one answer.
    pub fn deepgram_model(&self) -> String {
        self.deepgram
            .as_ref()
            .map(|d| d.model.clone())
            .unwrap_or_else(default_deepgram_model)
    }

    /// The `[deepgram]` formatting flags this config sends. Without the
    /// section, the defaults an empty one gets.
    pub fn deepgram_format(&self) -> deepgram::DeepgramFormat {
        self.deepgram
            .as_ref()
            .map(DeepgramConfig::format)
            .unwrap_or_default()
    }

    /// Batch OpenAI transcription uses the same default with or without
    /// an `[openai]` section.
    pub(crate) fn openai_model(&self) -> String {
        self.openai
            .as_ref()
            .map(|o| o.model.clone())
            .unwrap_or_else(default_openai_model)
    }

    /// Realtime shares `[openai] model` with batch transcription. Without
    /// the section it uses a different model, which drops the prompt.
    /// [`Config::inert_prompt_warnings`] and the request must agree on it.
    pub fn openai_realtime_model(&self) -> String {
        self.openai
            .as_ref()
            .map(|o| o.model.clone())
            .unwrap_or_else(|| "gpt-realtime-whisper".to_string())
    }

    /// The model file `local-transcribe` loads: [`LocalTranscribeConfig::model_file`]
    /// for `[general] language`, an absent section at its defaults.
    pub fn local_transcribe_model(&self) -> Option<TranscribeModelFile> {
        self.local_transcribe
            .clone()
            .unwrap_or_default()
            .model_file(&self.general.language)
    }

    /// What [`Config::validate`] says about `[general] backend =
    /// "local-transcribe"`. An error for a config that never transcribes: a
    /// `model` that is neither a catalog id nor a full path, `device =
    /// "gpu"` in a build without a GPU backend (the engine refuses to load),
    /// no catalog model for `[general] language`, or a catalog model that
    /// does not list it (every run fails). A warning for a model file that is
    /// not there, as for local-whisper: `whisrs setup` downloads it.
    fn validate_local_transcribe(&self) -> Result<Option<ConfigWarning>, WhisrsError> {
        let section = self.local_transcribe.clone().unwrap_or_default();
        if let Some(why) = section.model_refusal() {
            return Err(WhisrsError::Config(why));
        }
        if section.device == TranscribeDevice::Gpu && !GPU_BUILD {
            return Err(WhisrsError::Config(
                "[local-transcribe] device = \"gpu\", but this whisrs was built without a GPU \
                 backend (vulkan, cuda or hipblas), so the model cannot load. Set device = \
                 \"auto\" or \"cpu\"."
                    .to_string(),
            ));
        }
        let language = self.general.language.trim();
        let Some(file) = section.model_file(language) else {
            return Err(WhisrsError::Config(format!(
                "No local-transcribe model takes [general] language = \"{language}\". Set \
                 [local-transcribe] model to a .gguf file of your own that does, or use \
                 backend = \"local-whisper\" for this language."
            )));
        };
        if let Some(entry) = file.entry {
            if transcribe_language(language).is_some() && !entry.lists_language(language) {
                return Err(WhisrsError::Config(format!(
                    "[local-transcribe] model = \"{}\" does not take [general] language = \
                     \"{language}\". {}",
                    entry.id,
                    transcribe_language_way_out(language)
                )));
            }
        }
        if file.path.exists() {
            return Ok(None);
        }
        let path = file.path.display();
        let message = match file.entry {
            Some(entry) => format!(
                "Local transcribe backend selected but model file not found: {path}\n\
                 Run 'whisrs setup' to download {}.",
                entry.id
            ),
            None => format!(
                "Local transcribe backend selected but model file not found: {path}\n\
                 Check [local-transcribe] model, or run 'whisrs setup' to download a catalog \
                 model."
            ),
        };
        Ok(Some(ConfigWarning { message }))
    }

    /// Whether dictation with `backend` takes the streaming path, which
    /// ignores `[general] llm_post_process`.
    ///
    /// local-whisper streams unless `[local-whisper] segmentation = "none"`;
    /// a missing section means the default, `"silence"`, which streams.
    /// local-transcribe always streams, phrase by phrase.
    fn dictation_streams(&self, backend: &str) -> bool {
        match backend {
            "deepgram-streaming"
            | "openai-realtime"
            | "openai-compatible-realtime"
            | "local-transcribe" => true,
            "local-whisper" | "local" => !self
                .local_whisper
                .as_ref()
                .is_some_and(LocalWhisperConfig::is_unsegmented),
            _ => false,
        }
    }

    /// Only suggest disabling segmentation to users already on local-whisper.
    fn local_whisper_batch_hint(backend: &str) -> &'static str {
        match backend {
            "local-whisper" | "local" => {
                " To keep local-whisper, set [local-whisper] segmentation = \"none\", \
                 which types nothing until recording stops and then transcribes the \
                 whole recording at once."
            }
            _ => "",
        }
    }

    /// Load-time warnings about `[general] vocabulary` reaching Deepgram.
    ///
    /// The vocabulary rides to Deepgram as repeated `keyterm` query params, and
    /// both ways it can fail to arrive are invisible at run time: the backend
    /// logs the drop at `debug!`, which the daemon's default `info` filter
    /// hides. Say it once at load instead, the same way the GNOME/KDE
    /// window-tracker gap is reported.
    ///
    /// The `backend` gate is load-bearing, not decoration. `whisrs setup`
    /// writes a `[deepgram]` section, and people leave it behind when they
    /// switch backends — without the gate a `backend = "groq"` user with a
    /// stale `[deepgram] model = "nova-2"` and any vocabulary at all gets a
    /// bogus "vocabulary is ignored" warning on every daemon start, about a
    /// backend they are not using.
    fn deepgram_keyterm_warnings(&self, backend: &str) -> Vec<ConfigWarning> {
        let mut warnings = Vec::new();
        if !matches!(backend, "deepgram" | "deepgram-streaming") {
            return warnings;
        }

        // Blank entries are not terms, so a vocabulary of nothing but blanks
        // has nothing to warn about.
        let usable = deepgram::usable_keyterms(&self.general.vocabulary).count();
        if usable == 0 {
            return warnings;
        }

        let model = self.deepgram_model();
        if !deepgram::supports_keyterm(&model) {
            warnings.push(ConfigWarning {
                message: format!(
                    "[general] vocabulary is ignored with [deepgram] model = \"{model}\": \
                     keyterm prompting is a Nova-3/Flux feature and Deepgram rejects the \
                     parameter on older models, so the {usable} term(s) are dropped from every \
                     request. Switch to a nova-3 model to bias transcription toward them."
                ),
            });
            return warnings;
        }

        // One list, one count: `effective_keyterms` is the same function the
        // request builder slices with, so the number named here is the number
        // that goes on the wire.
        //
        // "N of M", not "the first N": `effective_keyterms` skips a term that
        // does not fit and keeps going, so the surviving terms are not a prefix
        // of the list.
        let effective = deepgram::effective_keyterms(&self.general.vocabulary).len();
        if effective < usable {
            warnings.push(ConfigWarning {
                message: format!(
                    "[general] vocabulary: {effective} of {usable} usable term(s) reach \
                     Deepgram. Keyterms are capped at {} bytes of query string, {} terms and \
                     {} words per request, because every term rides in the request URI: an \
                     oversized URI is rejected by the edge as a bare 400 that never mentions \
                     the vocabulary, and Deepgram's own 500-token keyterm cap is answered the \
                     same way. Terms that do not fit are skipped individually, so the ones \
                     that arrive are not necessarily the first ones. Trim the list to keep it \
                     predictable.",
                    deepgram::KEYTERM_QUERY_BUDGET_BYTES,
                    deepgram::KEYTERM_MAX_TERMS,
                    deepgram::KEYTERM_MAX_WORDS
                ),
            });
        }
        warnings
    }

    /// The warning for `[deepgram] paragraphs` with
    /// `backend = "deepgram-streaming"`, whose live socket returns no
    /// paragraphs. A section left behind on another backend says nothing.
    fn deepgram_paragraphs_warning(&self, backend: &str) -> Option<ConfigWarning> {
        let paragraphs = self.deepgram.as_ref().is_some_and(|d| d.paragraphs);
        (backend == "deepgram-streaming" && paragraphs).then(|| ConfigWarning {
            message: "[deepgram] paragraphs does nothing with backend = \"deepgram-streaming\", \
                      whose live socket returns no paragraphs. It applies with \
                      backend = \"deepgram\"."
                .to_string(),
        })
    }

    /// Resolve [`DeepgramHintChannel`] for this config.
    ///
    /// Reads the same two functions the request builder does —
    /// [`deepgram::supports_keyterm`] and [`deepgram::effective_keyterms`] —
    /// so the answer a warning is built on is the answer the wire gets. An
    /// empty vocabulary is [`DeepgramHintChannel::Live`] on a model that takes
    /// keyterm: there is nothing being dropped, and terms added now would
    /// arrive, so "use `[general] vocabulary`" is advice that works.
    ///
    /// Not gated on `[general] backend`, on purpose, and that is the
    /// difference from [`Config::deepgram_keyterm_warnings`]. This answers
    /// "would the vocabulary reach Deepgram *if* the user went there", which
    /// is the question a warning on another backend has to ask before naming
    /// deepgram as a destination.
    fn deepgram_hint_channel(&self) -> DeepgramHintChannel {
        if !deepgram::supports_keyterm(&self.deepgram_model()) {
            return DeepgramHintChannel::Unsupported;
        }
        let usable = deepgram::usable_keyterms(&self.general.vocabulary).count();
        if usable > 0 && deepgram::effective_keyterms(&self.general.vocabulary).is_empty() {
            return DeepgramHintChannel::NothingFits { usable };
        }
        DeepgramHintChannel::Live
    }

    /// Warn once per model, even when dictation and recordings share it.
    /// Shutdown dates from <https://developers.openai.com/api/docs/deprecations>.
    fn openai_model_warnings(&self, backend: &str) -> Vec<ConfigWarning> {
        let mut warnings = Vec::new();
        let mut warn = |section: &str, model: &str, date: &str, replacement: &str| {
            warnings.push(ConfigWarning {
                message: format!(
                    "[{section}] model = \"{model}\" stops working on {date}. \
                     Switch to model = \"{replacement}\"."
                ),
            });
        };
        if let Some(chat) = self.llm.as_ref().filter(|c| llm::is_openai_url(&c.api_url)) {
            if matches!(
                chat.model.as_str(),
                "gpt-4o-mini"
                    | "gpt-4o-mini-2024-07-18"
                    | "gpt-4o"
                    | "gpt-4o-2024-08-06"
                    | "gpt-4o-2024-11-20"
                    | "gpt-4.1"
                    | "gpt-4.1-2025-04-14"
                    | "gpt-4.1-mini"
                    | "gpt-4.1-mini-2025-04-14"
            ) {
                warn(
                    "llm",
                    &chat.model,
                    "2027-01-14",
                    &llm::LlmConfig::default().model,
                );
            }
        }
        let recording = cfg!(feature = "recording")
            && self
                .recording
                .as_ref()
                .and_then(|r| r.backend.as_deref())
                .is_some_and(|name| name.trim() == "openai");
        let transcribing = recording || matches!(backend, "openai" | "openai-realtime");
        if let Some(openai) = self.openai.as_ref().filter(|_| transcribing) {
            let date = match openai.model.as_str() {
                "gpt-4o-mini-transcribe-2025-03-20" => "2027-01-20",
                "whisper-1"
                | "gpt-4o-transcribe"
                | "gpt-4o-transcribe-diarize"
                | "gpt-4o-mini-transcribe"
                | "gpt-4o-mini-transcribe-2025-12-15" => "2027-02-26",
                _ => return warnings,
            };
            warn("openai", &openai.model, date, &default_openai_model());
        }
        warnings
    }

    /// Load-time warnings about `[openai] languages` that will not reach the
    /// wire as written.
    ///
    /// The list is sent only on `openai-realtime` with a model that passes
    /// [`openai_model_supports_languages`], the same gate
    /// `OpenAiSessionUpdate::new` applies. Anywhere else it is inert, so this
    /// warns rather than errors: an `Err` would make `whisrs config` refuse to
    /// save and hide every later warning, over a key that never reaches the
    /// wire. Called after `validate`'s backend match, not inside an arm of it,
    /// so a list left behind on any backend (`groq` included) is reported.
    ///
    /// Blank codes are dropped by `OpenAIRealtimeBackend::with_languages`
    /// before they reach the wire; this only says so.
    fn openai_languages_warnings(&self, backend: &str) -> Vec<ConfigWarning> {
        let Some(openai) = self.openai.as_ref().filter(|o| !o.languages.is_empty()) else {
            return Vec::new();
        };
        let message = if backend != "openai-realtime" {
            format!(
                "[openai] languages is ignored with backend = \"{backend}\": only \
                 openai-realtime with gpt-live-transcribe or gpt-transcribe sends it. Remove \
                 it, or switch to backend = \"openai-realtime\" with model = \
                 \"gpt-live-transcribe\"."
            )
        } else if !openai_model_supports_languages(&self.openai_realtime_model()) {
            format!(
                "[openai] languages is ignored on [openai] model = \"{}\": only \
                 gpt-live-transcribe and gpt-transcribe take language hints. Remove it, or \
                 switch to model = \"gpt-live-transcribe\".",
                self.openai_realtime_model()
            )
        } else {
            let blanks = openai
                .languages
                .iter()
                .filter(|code| code.trim().is_empty())
                .count();
            if blanks == 0 {
                return Vec::new();
            }
            format!(
                "[openai] languages has {blanks} blank code(s), which are skipped. Remove them."
            )
        };
        vec![ConfigWarning { message }]
    }

    fn validate_asr_sidecar(&self) -> Result<Vec<ConfigWarning>, WhisrsError> {
        let Some(config) = &self.asr_sidecar else {
            return Ok(Vec::new());
        };
        let sidecar = |backend: &str| matches!(backend.trim(), "asr-sidecar" | "asr" | "vibevoice");
        let recording = cfg!(feature = "recording")
            && self
                .recording
                .as_ref()
                .and_then(|r| r.backend.as_deref())
                .is_some_and(sidecar);
        let dictation = sidecar(&self.general.backend);
        if !(dictation || recording) {
            return Ok(Vec::new());
        }
        for name in config.extra_fields.keys() {
            AsrSidecarConfig::validate_extra_field_name(name)?;
        }
        if crate::config::catalog::is_openrouter(&config.url) {
            return Ok(self.openrouter_prompt_warnings(dictation));
        }
        Ok(Vec::new())
    }

    /// Load-time warning that OpenRouter drops `[general] prompt` and
    /// `[general] vocabulary`. The asr-sidecar backend sends them (as
    /// `hotwords`), and OpenRouter takes the field and ignores it on every one
    /// of its speech-to-text models, so nothing at run time says they are
    /// lost. Said once, when dictation (`[general] backend`) or recordings
    /// (`[recording] backend`) use the asr-sidecar backend on an OpenRouter
    /// `[asr-sidecar] url`, naming only what those paths send: dictation
    /// both, recordings only the vocabulary (`recording_transcription_config`
    /// sends no prompt). Blank is absent, as in
    /// [`Config::inert_prompt_warnings`].
    fn openrouter_prompt_warnings(&self, dictation: bool) -> Vec<ConfigWarning> {
        let has_prompt = dictation
            && self
                .general
                .prompt
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
        let has_terms = self
            .general
            .vocabulary
            .iter()
            .any(|term| !term.trim().is_empty());
        let ignored = match (has_prompt, has_terms) {
            (false, false) => return Vec::new(),
            (true, false) => "[general] prompt is",
            (false, true) => "[general] vocabulary is",
            (true, true) => "[general] prompt and vocabulary are",
        };
        vec![ConfigWarning {
            message: format!(
                "{ignored} ignored on OpenRouter ([asr-sidecar] url): none of its \
                 speech-to-text models takes a prompt or vocabulary. [replacements] still \
                 fixes words after transcription."
            ),
        }]
    }

    /// Load-time warnings about `[general] prompt` and `[general] vocabulary`
    /// being discarded by a backend that puts no prompt on the wire.
    ///
    /// Both keys are documented as hints to the transcription backend, and on
    /// Deepgram and the two realtime backends the hint is built, handed to the
    /// backend, and thrown away because the wire format has nowhere to put it.
    /// Nothing says so at run time, and nothing can: there is no request field
    /// to log as missing, so the only symptom is a vocabulary that never seems
    /// to help. Say it once at load, the way the keyterm gate above does.
    ///
    /// The backend gate must mirror each backend's
    /// `TranscriptionBackend::sends_prompt`, which is the authority — that is
    /// the flag the pipeline reads, and a warning that disagrees with it is
    /// worse than no warning at all. `openai-realtime` is per-model rather
    /// than per-backend there (gpt-realtime-whisper gets `prompt = None` in the
    /// `session.update`, every other model gets a real one), so it is gated on
    /// the same [`openai_model_supports_prompt`] call the backend itself makes,
    /// through [`Config::openai_realtime_model`].
    ///
    /// Deepgram is deliberately absent from the vocabulary warning, and that
    /// asymmetry is the whole point of splitting the two. Deepgram has a
    /// second channel the realtime backends do not: the terms ride as
    /// `keyterm` query params and really do bias transcription, so only the
    /// free-form `prompt` is inert there. Warning about vocabulary on Deepgram
    /// would push people off the one hint that works, and would contradict
    /// [`Config::deepgram_keyterm_warnings`], which reports the real reasons a
    /// keyterm gets dropped — both of which this function has to route around,
    /// because that warning has two ways to say the vocabulary is not
    /// arriving. On a pre-Nova-3 `[deepgram] model` the second channel is dead
    /// for every term; on a model that does take keyterm, the keyterm limits
    /// can still drop every term in the list. Either way the prompt warning
    /// must not send the user to a `[general] vocabulary` the warning right
    /// above it has just called dropped, so the destination comes off
    /// [`Config::deepgram_hint_channel`]: the model switch when keyterm is
    /// unsupported, trimming the list when nothing fits, and the vocabulary
    /// itself only when it would actually carry terms.
    ///
    /// `local-transcribe` is per-model too, resolved through
    /// [`Config::local_transcribe_model`]. No catalog model takes a prompt (one
    /// that did would need a flag on [`TranscribeModel`], as `vocabulary` is,
    /// and this gate would read it), so the prompt warns on every one. The
    /// vocabulary rides a channel of its own there, the run's terms rather
    /// than the prompt, which only a model without vocabulary support (the
    /// Cohere models) drops; only those get the vocabulary warning. A `.gguf`
    /// of the user's own gets neither: what it takes is known once the engine
    /// loads it, and `sends_prompt` answers false before then for want of an
    /// answer, not because the prompt is dropped.
    ///
    /// `local-vosk` and `local-parakeet` answer `false` as well, but their
    /// `transcribe()` bails with "not yet implemented" — nothing is discarded
    /// because nothing is transcribed. They get no warning, and like every
    /// other recommendation in this file they are never named as a way out.
    ///
    /// Neither is `local-whisper`, which is why the "switch to" lists here
    /// stop at groq, openai and asr-sidecar. It is a real backend and it does
    /// send the prompt, but the `whisrs-linux-{x86_64,aarch64}-minimal`
    /// release artifacts are built `--no-default-features --features
    /// tray,overlay,hooks,recording,mcp,opus`, and in those binaries the stub
    /// that stands in for it bails with "local-whisper feature not enabled".
    /// Half the artifacts this project ships cannot act on that advice, and a
    /// warning cannot tell which binary it is running in. The test helper
    /// `assert_inert_prompt_advice_is_reachable` holds the line, and it bans
    /// the name from the whole message rather than from the recommendation
    /// sentences alone: a message here has no other reason to say it, so
    /// there is nothing to lose by refusing every phrasing at once.
    /// `local-transcribe` is left out of those builds too, so it is never a
    /// destination either: its own messages name it only as the backend in
    /// use, and their way out within it is another `[local-transcribe] model`.
    fn inert_prompt_warnings(&self, backend: &str) -> Vec<ConfigWarning> {
        /// Which promptless backend the two messages below are describing.
        ///
        /// An enum rather than the raw backend string or an `Option<String>`
        /// with a `None` catch-all, because both message bodies are
        /// backend-specific prose. The catch-all this replaced printed "the
        /// Deepgram API has no prompt field" for anything that was not
        /// `openai-realtime`, and hardcoded the literal
        /// `openai-compatible-realtime` into the vocabulary message — both
        /// true only for as long as Deepgram and Lemonade were the whole
        /// list, and both silently wrong for the next backend added to the
        /// gate. A new promptless backend now needs a variant here, and a
        /// variant with no arm is a compile error in both matches rather
        /// than a warning naming an API the user is not talking to.
        enum InertPromptCase {
            /// `deepgram` / `deepgram-streaming`: neither the REST nor the
            /// WebSocket API has a prompt field, but the vocabulary has a
            /// second channel — the `keyterm` query params — so only the
            /// prompt is inert. Carries the resolved `[deepgram] model` and
            /// the state of that channel, because whether it is worth pointing
            /// at depends on both the model and the terms.
            Deepgram {
                model: String,
                channel: DeepgramHintChannel,
            },
            /// `openai-compatible-realtime`: `LemonadeSessionUpdate::new`
            /// takes no prompt argument at all, so both keys are inert.
            Lemonade,
            /// `openai-realtime` on gpt-realtime-whisper, the model `whisrs
            /// setup` preselects and the only one that takes no prompt.
            /// Carries the model, because the other models on the same backend
            /// do send the prompt and the message has to name which one the
            /// user is on.
            OpenAiRealtimePromptless { model: String },
            /// `local-transcribe` on a catalog model, none of which takes a
            /// prompt. The vocabulary goes to the engine as terms of their
            /// own, which only a model without vocabulary support drops.
            /// Carries the entry, and how the message names it: the
            /// `[local-transcribe] model` the user set, or the default for
            /// `[general] language`.
            LocalTranscribe {
                entry: &'static TranscribeModel,
                named: String,
            },
        }

        let mut warnings = Vec::new();

        // Resolved once, so the two message bodies below cannot disagree
        // about which backend they are describing. Every backend that does
        // send the prompt returns early here.
        let case = match backend {
            "deepgram" | "deepgram-streaming" => InertPromptCase::Deepgram {
                model: self.deepgram_model(),
                channel: self.deepgram_hint_channel(),
            },
            "openai-compatible-realtime" => InertPromptCase::Lemonade,
            "openai-realtime" => {
                let model = self.openai_realtime_model();
                if !openai_model_supports_prompt(&model) {
                    InertPromptCase::OpenAiRealtimePromptless { model }
                } else {
                    return warnings;
                }
            }
            "local-transcribe" => {
                // No entry: a `.gguf` of the user's own, unknown until it
                // loads, or no model at all, which `validate` refuses.
                let Some(entry) = self.local_transcribe_model().and_then(|file| file.entry) else {
                    return warnings;
                };
                let set = self
                    .local_transcribe
                    .as_ref()
                    .and_then(|s| s.model.as_deref())
                    .is_some_and(|m| !m.trim().is_empty());
                let named = if set {
                    format!("[local-transcribe] model = \"{}\"", entry.id)
                } else {
                    format!(
                        "model \"{}\" (the default for [general] language = \"{}\")",
                        entry.id,
                        self.general.language.trim()
                    )
                };
                InertPromptCase::LocalTranscribe { entry, named }
            }
            _ => return warnings,
        };

        // Blank is absent. For the prompt that matches the daemon's
        // `transcription_prompt` exactly: it trims and filters the prompt
        // before joining, so a whitespace-only prompt loses nothing and must
        // not be reported as if it did.
        //
        // For the vocabulary it does not match, and the difference is
        // deliberate rather than a bug in either place. `transcription_prompt`
        // joins *every* entry — `vocabulary = ["a", "   "]` really does put
        // both into the runtime prompt — so a blank term is not filtered on
        // the way to the wire. Counting it here would still be wrong: a
        // whitespace entry biases nothing, so reporting it as a lost term
        // would name a loss the user cannot act on. The count is
        // `deepgram::usable_keyterms`'s definition of a term, which is the
        // one the rest of this file already uses.
        let has_prompt = self
            .general
            .prompt
            .as_deref()
            .map(str::trim)
            .is_some_and(|p| !p.is_empty());
        let terms = self
            .general
            .vocabulary
            .iter()
            .filter(|term| !term.trim().is_empty())
            .count();

        if has_prompt {
            warnings.push(ConfigWarning {
                message: match &case {
                    // Deepgram with a live keyterm channel: the prompt is gone,
                    // but the vocabulary really does arrive, so send them
                    // there. Live includes "no vocabulary set yet" — nothing
                    // is being dropped, and terms added now would arrive.
                    InertPromptCase::Deepgram {
                        channel: DeepgramHintChannel::Live,
                        ..
                    } => {
                        format!(
                            "[general] prompt is ignored with backend = \"{backend}\": the \
                             Deepgram API has no prompt field, so the hint is dropped before the \
                             request is built and nothing reaches the model. Use [general] \
                             vocabulary instead, which rides to Deepgram as keyterm query params \
                             and does bias transcription."
                        )
                    }
                    // Deepgram on a model that takes keyterm, with a
                    // vocabulary the keyterm limits drop whole:
                    // `deepgram_keyterm_warnings` has just reported "0 of N
                    // usable term(s) reach Deepgram", so "use [general]
                    // vocabulary, it does bias transcription" would recommend
                    // a channel that is delivering nothing. The channel is not
                    // dead, though — trimming the list is what revives it, and
                    // that is a different way out from the model switch below.
                    InertPromptCase::Deepgram {
                        model,
                        channel: DeepgramHintChannel::NothingFits { usable },
                    } => format!(
                        "[general] prompt is ignored with backend = \"{backend}\": the Deepgram \
                         API has no prompt field, so the hint is dropped before the request is \
                         built and nothing reaches the model. Deepgram's own hint channel is the \
                         keyterm query param, which [deepgram] model = \"{model}\" does take — \
                         but none of the {usable} term(s) in [general] vocabulary fit the keyterm \
                         limits, so that channel is carrying nothing either, as the [general] \
                         vocabulary warning alongside this one says. Trim [general] vocabulary \
                         until at least one term fits to get a hint channel back."
                    ),
                    // Deepgram on a pre-Nova-3 model: the vocabulary channel
                    // is dead for every term, and `deepgram_keyterm_warnings`
                    // has already said so in the line right above this one.
                    // Recommending `[general] vocabulary` here would recommend
                    // exactly what that warning just called dropped, so point
                    // at the model switch that revives it instead.
                    InertPromptCase::Deepgram {
                        model,
                        channel: DeepgramHintChannel::Unsupported,
                    } => format!(
                        "[general] prompt is ignored with backend = \"{backend}\": the Deepgram \
                         API has no prompt field, so the hint is dropped before the request is \
                         built and nothing reaches the model. Deepgram's own hint channel is the \
                         keyterm query param, and [deepgram] model = \"{model}\" does not take \
                         that either, because keyterm is a Nova-3/Flux feature, so nothing \
                         biases transcription on this model at all. Switch [deepgram] model to \
                         a nova-3 model to get a hint channel back."
                    ),
                    InertPromptCase::Lemonade => format!(
                        "[general] prompt is ignored with backend = \"{backend}\": the realtime \
                         server's session.update carries no prompt field, so the hint never \
                         reaches the wire. Switch to a backend that sends it (groq, openai, \
                         asr-sidecar) to use a prompt."
                    ),
                    InertPromptCase::OpenAiRealtimePromptless { model } => format!(
                        "[general] prompt is ignored with backend = \"{backend}\" on [openai] \
                         model = \"{model}\": gpt-realtime-whisper takes no prompt, so the \
                         session.update omits it and the hint never reaches the wire. Switch \
                         [openai] model to gpt-live-transcribe or gpt-transcribe to send it, \
                         or to a backend that always does (groq, openai, asr-sidecar)."
                    ),
                    // A model that takes vocabulary has a hint channel left.
                    InertPromptCase::LocalTranscribe { entry, named } if entry.vocabulary => {
                        format!(
                            "[general] prompt is ignored with backend = \"{backend}\" on \
                             {named}: {} takes no prompt, so the hint never reaches the model. \
                             Use [general] vocabulary instead, which it does take.",
                            entry.label
                        )
                    }
                    InertPromptCase::LocalTranscribe { entry, named } => format!(
                        "[general] prompt is ignored with backend = \"{backend}\" on {named}: \
                         {} takes no prompt, so the hint never reaches the model. Switch to a \
                         backend that sends it (groq, openai, asr-sidecar) to use a prompt.",
                        entry.label
                    ),
                },
            });
        }

        if terms > 0 {
            let message = match &case {
                // The second channel: on Deepgram the vocabulary is not
                // folded into the prompt at all, it becomes `keyterm` params.
                // Only the prompt is lost there, so this warning must never
                // fire — including on a pre-Nova-3 model, where the terms
                // really are dropped but
                // [`Config::deepgram_keyterm_warnings`] is the one that says
                // so, with the model named.
                InertPromptCase::Deepgram { .. } => None,
                InertPromptCase::Lemonade => {
                    // "or to deepgram" is a way out only if the vocabulary
                    // would ride the keyterm channel once the user got there,
                    // and that is decided by the `[deepgram] model` already in
                    // this config — routinely a stale one, because `whisrs
                    // setup` writes a `[deepgram]` section and people leave it
                    // behind when they switch backends. That staleness is the
                    // exact scenario `deepgram_keyterm_warnings` is gated on
                    // the active backend for, so nothing else is watching:
                    // follow this clause with a leftover `model = "nova-2"`,
                    // or with a vocabulary the keyterm limits drop whole, and
                    // the terms are dropped again at the destination with no
                    // warning saying why.
                    let deepgram_clause = match self.deepgram_hint_channel() {
                        DeepgramHintChannel::Live => {
                            ", or to deepgram, which sends vocabulary as keyterm query params"
                        }
                        DeepgramHintChannel::NothingFits { .. }
                        | DeepgramHintChannel::Unsupported => "",
                    };
                    Some(format!(
                        "[general] vocabulary is ignored with backend = \"{backend}\": the \
                         {terms} term(s) are folded into the transcription prompt, and the \
                         realtime server's session.update carries no prompt field, so they \
                         reach nothing. \
                         Switch to a backend that sends the prompt (groq, openai, \
                         asr-sidecar){deepgram_clause}."
                    ))
                }
                InertPromptCase::OpenAiRealtimePromptless { model } => Some(format!(
                    "[general] vocabulary is ignored with backend = \"{backend}\" on [openai] \
                     model = \"{model}\": the {terms} term(s) are folded into the transcription \
                     prompt, and gpt-realtime-whisper takes no prompt, so they reach nothing. \
                     Switch [openai] model to gpt-live-transcribe or gpt-transcribe, or to a \
                     backend that always sends the prompt (groq, openai, asr-sidecar)."
                )),
                // The terms go to the engine on their own, not in the
                // prompt: only a model that takes no vocabulary drops them.
                // The way out is a model for `[general] language` that takes
                // them, else `[replacements]`, which works on any model.
                InertPromptCase::LocalTranscribe { entry, named } => {
                    (!entry.vocabulary).then(|| {
                        let takers = transcribe_models_taking(&self.general.language, true);
                        let way_out = if takers.is_empty() {
                            "Use [replacements] to fix words after transcription, or switch to a \
                         backend that sends the prompt (groq, openai, asr-sidecar)."
                                .to_string()
                        } else {
                            format!(
                                "Switch [local-transcribe] model to {}, which {} it, or use \
                             [replacements] to fix words after transcription.",
                                or_list(&takers),
                                if takers.len() == 1 { "takes" } else { "take" }
                            )
                        };
                        format!(
                            "[general] vocabulary is ignored with backend = \"{backend}\" on \
                         {named}: {} takes no vocabulary, so the {terms} term(s) reach nothing. \
                         {way_out}",
                            entry.label
                        )
                    })
                }
            };
            if let Some(message) = message {
                warnings.push(ConfigWarning { message });
            }
        }

        warnings
    }

    /// Check if any transcription backend has an API key configured.
    pub fn has_any_backend_configured(&self) -> bool {
        let has_deepgram = self
            .deepgram
            .as_ref()
            .map(|d| !d.api_key.is_empty())
            .unwrap_or(false)
            || std::env::var("WHISRS_DEEPGRAM_API_KEY")
                .map(|k| !k.is_empty())
                .unwrap_or(false);

        let has_groq = self
            .groq
            .as_ref()
            .map(|g| !g.api_key.is_empty())
            .unwrap_or(false)
            || std::env::var("WHISRS_GROQ_API_KEY")
                .map(|k| !k.is_empty())
                .unwrap_or(false);

        let has_openai = self
            .openai
            .as_ref()
            .map(|o| !o.api_key.is_empty())
            .unwrap_or(false)
            || std::env::var("WHISRS_OPENAI_API_KEY")
                .map(|k| !k.is_empty())
                .unwrap_or(false);

        // local-transcribe runs with no section: the model follows the
        // language, and the writer leaves out a section of defaults.
        let has_local = self.local_whisper.is_some()
            || self.local_transcribe.is_some()
            || self.general.backend == "local-transcribe"
            || self.local_vosk.is_some()
            || self.local_parakeet.is_some();

        let has_asr_sidecar = self
            .asr_sidecar
            .as_ref()
            .map(|v| !v.url.trim().is_empty())
            .unwrap_or(false);

        let has_openai_compatible_realtime = self
            .openai_compatible_realtime
            .as_ref()
            .map(|v| !v.url.trim().is_empty())
            .unwrap_or(false);

        has_deepgram
            || has_groq
            || has_openai
            || has_local
            || has_asr_sidecar
            || has_openai_compatible_realtime
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `0.3` written by hand stays `0.3` through a save, not the `f32`
    /// widened to `f64`.
    #[test]
    fn f32_settings_round_trip_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let toml = "[general]\naudio_feedback_volume = 0.3\n[tts]\nspeed = 1.2\nvolume = 0.7\n";
        std::fs::write(&path, toml).unwrap();
        let config: Config = toml::from_str(toml).unwrap();
        crate::config::write::write_config_to(&config, &path).unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        let fresh = toml::to_string(&config).unwrap();
        for line in ["audio_feedback_volume = 0.3", "speed = 1.2", "volume = 0.7"] {
            assert!(out.lines().any(|s| s == line), "{line} missing in {out}");
            assert!(
                fresh.lines().any(|s| s == line),
                "{line} missing in {fresh}"
            );
        }
        let back: Config = toml::from_str(&fresh).unwrap();
        assert_eq!(back.general.audio_feedback_volume, 0.3);
    }

    #[test]
    fn hex_colors_parse_in_every_form() {
        assert_eq!(parse_hex_color("#F97316"), Some([255, 0xF9, 0x73, 0x16]));
        assert_eq!(parse_hex_color(" 456 "), Some([255, 0x44, 0x55, 0x66]));
        assert_eq!(parse_hex_color("#11223380"), Some([0x80, 0x11, 0x22, 0x33]));
    }

    /// A multi-byte character must not panic the byte slicing; it is not a
    /// color, and neither is a sign `from_str_radix` would take.
    #[test]
    fn a_hex_color_with_a_non_hex_character_is_none() {
        for input in ["#é1", "#é12", "#1é", "#ab€", "#+12345", "#12345g", "", "#"] {
            assert_eq!(parse_hex_color(input), None, "{input:?}");
        }
    }

    #[test]
    fn cloud_backend_sections_parse_without_api_key() {
        // `api_key` is optional: a `[groq]` section kept for its `model`
        // (with the key supplied via the WHISRS_GROQ_API_KEY env var) must
        // parse, or the daemon discards the *whole* config. An empty value
        // means "resolve from the environment".
        let cfg: Config =
            toml::from_str("[general]\nbackend = \"groq\"\n[groq]\nmodel = \"whisper-large-v3\"\n")
                .unwrap();
        assert_eq!(cfg.general.backend, "groq");
        let groq = cfg.groq.expect("groq section should deserialize");
        assert!(groq.api_key.is_empty());
        assert_eq!(groq.model, "whisper-large-v3");

        // Same for the other cloud sections.
        let cfg: Config =
            toml::from_str("[general]\nbackend = \"deepgram\"\n[deepgram]\nmodel = \"nova-3\"\n[openai]\nmodel = \"gpt-4o-transcribe\"\n")
                .unwrap();
        assert_eq!(cfg.deepgram.unwrap().api_key, "");
        assert_eq!(cfg.openai.unwrap().api_key, "");
    }

    #[test]
    fn local_model_sections_parse_without_model_path() {
        // Empty is the modelled "absent" state for these two: `validate`
        // already treats `model_path.is_empty()` as "model directory not
        // found. Run 'whisrs setup'", so an omitted key must reach that
        // warning rather than discard the whole config.
        let cfg: Config =
            toml::from_str("[general]\nbackend = \"deepgram\"\n[local-vosk]\n[local-parakeet]\n")
                .unwrap();
        assert_eq!(
            cfg.local_vosk
                .expect("local-vosk section should deserialize")
                .model_path,
            ""
        );
        assert_eq!(
            cfg.local_parakeet
                .expect("local-parakeet section should deserialize")
                .model_path,
            ""
        );
    }

    #[test]
    fn openai_compatible_realtime_without_url_reaches_validate() {
        // Without `url` the section still deserializes, so the user gets
        // `validate`'s error that names the key to add, not a whole-config
        // parse failure.
        let cfg: Config = toml::from_str(
            "[general]\nbackend = \"openai-compatible-realtime\"\n\
             [openai-compatible-realtime]\nmodel = \"Whisper-Tiny\"\n",
        )
        .unwrap();
        let realtime = cfg
            .openai_compatible_realtime
            .as_ref()
            .expect("openai-compatible-realtime section should deserialize");
        assert_eq!(realtime.url, "");
        assert_eq!(realtime.model, "Whisper-Tiny");

        // This arm reads no `WHISRS_*_API_KEY`, so the outcome does not
        // depend on the ambient environment.
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("no WebSocket URL configured"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn whisper_model_path_has_one_source() {
        // Two routes reach a `model_path` the user never wrote: serde, for a
        // `[local-whisper]` section that omits the key, and
        // `LocalWhisperConfig::default`, which is what `validate` and the
        // daemon's backend factory fall back to when the section is absent
        // entirely. Both must land on `default_whisper_model_path`, or the
        // daemon warns about one file and loads another.
        let defaulted: Config =
            toml::from_str("[general]\nbackend = \"local-whisper\"\n[local-whisper]\n").unwrap();
        let from_serde = defaulted
            .local_whisper
            .expect("local-whisper section should deserialize");
        let from_default = LocalWhisperConfig::default();

        assert_eq!(from_serde.model_path, default_whisper_model_path());
        assert_eq!(from_default.model_path, default_whisper_model_path());
        assert_eq!(from_serde.model_path, from_default.model_path);
        assert_eq!(from_serde.segmentation, from_default.segmentation);
        assert_eq!(from_serde.phrase_silence_ms, from_default.phrase_silence_ms);
        assert_eq!(from_serde.flash_attn, from_default.flash_attn);
        assert!(!from_default.flash_attn);
    }

    /// The keys the load-time warning names: each unknown leaf by its full
    /// path, a serde alias as known, and nothing for a file that is not a
    /// config.
    #[test]
    fn unknown_config_keys_reports_exactly_the_unknown_leaves() {
        let rows: [(&str, &[&str]); 9] = [
            ("bogus = 1\n[general]\nbackend = \"groq\"\n", &["bogus"]),
            // `[local]` aliases `[local-whisper]`, `[asr]` aliases `[asr-sidecar]`.
            ("[local]\nmodel_path = \"/models/ggml.bin\"\n", &[]),
            ("[asr]\nurl = \"http://127.0.0.1:9999/transcribe\"\n", &[]),
            // `read` aliases `speak`, so it is known; the typo beside it is
            // still reported, as is one beside an alias section's real key.
            (
                "[hotkeys]\nread = \"Super+Shift+R\"\nbogus = \"Super+X\"\n",
                &["hotkeys.bogus"],
            ),
            (
                "[local]\nmodel_path = \"/models/ggml.bin\"\nbogus = 1\n",
                &["local.bogus"],
            ),
            (
                "[general]\nbackend = \"groq\"\n[input]\npaste = true\n",
                &[],
            ),
            ("not [valid toml", &[]),
            // Valid TOML that does not deserialize: nothing, rather than every
            // key in it. The scan returns `Err` for it, and this swallows it.
            (
                "[general]\nbackend = \"groq\"\nsilence_timeout_ms = \"2000\"\nbogus = 1\n",
                &[],
            ),
            // `nan != nan`, so comparing parsed values directly would silence
            // every warning in the file, not just the one in this section.
            (
                "[general]\naudio_feedback_volume = nan\nbogus = 1\n[input]\npast = true\n",
                &["general.bogus", "input.past"],
            ),
        ];
        for (contents, want) in rows {
            assert_eq!(unknown_config_keys(contents), want, "{contents:?}");
            // The preserve set holds exactly these keys: empty exactly when
            // none is unknown.
            if let Ok(preserved) = PreservedKeys::from_config_str(contents) {
                assert_eq!(preserved.is_empty(), want.is_empty(), "{contents:?}");
            }
        }
    }

    #[test]
    fn replacements_parse_and_are_known_keys() {
        let toml = "[replacements]\n\"package build\" = \"PKGBUILD\"\n";
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.replacements["package build"], "PKGBUILD");
        assert!(unknown_config_keys(toml).is_empty());
        assert!(unknown_config_keys("[replacements]\n").is_empty());
    }

    #[test]
    fn replacements_warn_on_blank_and_colliding_keys() {
        let config: Config = toml::from_str(
            "[replacements]\n\" \" = \"x\"\n\"Foo Bar\" = \"a\"\n\"foo-bar\" = \"b\"\n",
        )
        .unwrap();
        let messages: Vec<String> = config
            .replacement_warnings()
            .into_iter()
            .map(|w| w.message)
            .collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages[0].contains("blank"));
        assert!(messages[1].contains("\"Foo Bar\" and \"foo-bar\""));
    }

    #[test]
    fn unknown_keys_warning_is_none_when_nothing_is_unknown() {
        assert!(unknown_keys_warning(Path::new("/tmp/config.toml"), &[]).is_none());
    }

    #[test]
    fn unknown_keys_warning_is_the_one_message_every_path_prints() {
        let warning = unknown_keys_warning(
            Path::new("/home/u/.config/whisrs/config.toml"),
            &["input.past".to_string(), "deepgram.bogus".to_string()],
        );
        assert_eq!(
            warning.as_deref(),
            Some(
                "Unknown keys in config at /home/u/.config/whisrs/config.toml ignored: \
                 input.past, deepgram.bogus"
            )
        );
    }

    /// The tripwire for the hazard documented on `record_prunable_tables`.
    ///
    /// That guard infers "this table name is a serde alias" from "deleting the
    /// table changes the parse". The two agree only because every aliased field
    /// in the schema is an `Option<_>`. Put an alias on a non-`Option`
    /// `#[serde(default)]` field and deleting it reparses to the same default,
    /// the guard calls it prunable, and the writer emits both the alias and the
    /// canonical name — `duplicate field`, config discarded, defaults loaded.
    /// Demonstrated with `alias = "in"` on `Config::input`.
    ///
    /// So pin both halves: which aliases exist, and that each one sits on an
    /// `Option`. Adding an alias fails this test; the fix is to read the
    /// warning on `record_prunable_tables` before touching the assertion.
    ///
    /// This is a text scan, not reflection, so it sees exactly the files listed
    /// below: `src/config/types.rs` and `src/llm.rs` — today's complete set of
    /// modules declaring a `Deserialize` type reachable from [`Config`]
    /// (`llm::LlmConfig` and `llm::LlmCommandConfig` are the ones outside this
    /// file). Put a config struct in a third module and its aliases are
    /// invisible here until that file joins the list.
    #[test]
    fn every_serde_alias_names_an_optional_section() {
        const NEEDLE: &str = "alias = \"";

        // alias -> (file, the source line of the field it annotates)
        let mut found: BTreeMap<String, (&str, &str)> = BTreeMap::new();
        for (file, source) in [
            ("src/config/types.rs", include_str!("types.rs")),
            ("src/llm.rs", include_str!("../llm.rs")),
        ] {
            let lines: Vec<&str> = source.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                if !line.trim_start().starts_with("#[serde(") || !line.contains(NEEDLE) {
                    continue;
                }
                let field = *lines
                    .get(index + 1)
                    .expect("a serde attribute is followed by the field it annotates");
                for chunk in line.split(NEEDLE).skip(1) {
                    let alias = chunk.split('"').next().expect("alias is a quoted string");
                    found.insert(alias.to_string(), (file, field));
                }
            }
        }

        assert_eq!(
            found.keys().cloned().collect::<Vec<_>>(),
            vec![
                "asr".to_string(),
                "ibus_drafts".to_string(),
                "local".to_string(),
                "read".to_string(),
                "vibevoice".to_string()
            ],
            "the schema's serde aliases changed; see the hazard note on \
             `record_prunable_tables` before updating this list"
        );

        for (alias, (file, field)) in &found {
            assert!(
                field.contains("Option<"),
                "`{alias}` aliases the non-`Option` field `{}` in {file}. The \
                 whole-table guard in `record_prunable_tables` infers \
                 alias-ness from a reparse, which only works for `Option<_>`: \
                 deleting a non-`Option` `#[serde(default)]` section reparses \
                 to the same value, so the guard would keep the aliased \
                 spelling *and* the canonical one, and serde rejects that with \
                 `duplicate field`.",
                field.trim()
            );
        }

        // The section aliases (key aliases are covered by
        // `the_preserve_matrix_holds_and_every_rewrite_still_loads`)
        // are the ones the guard has to drop whole. The serde default on
        // `LocalWhisperConfig::model_path` lets `[local] bogus = 1` deserialize,
        // so `[local]` can be wholly unknown exactly like `[asr]`.
        for section in ["asr", "vibevoice", "local"] {
            let contents = format!("[general]\nbackend = \"groq\"\n[{section}]\nbogus = 1\n");
            // Without this the row can pass for the wrong reason: a fixture
            // that stops deserializing reports nothing, so the node is empty
            // and `table_prunable` is false however the guard behaves.
            assert_eq!(
                unknown_config_keys(&contents),
                vec![format!("{section}.bogus")],
                "fixture no longer exercises the whole-table guard"
            );
            let preserved = PreservedKeys::from_config_str(&contents)
                .expect("fixture is a config the preserve set can describe");
            assert!(
                !preserved.table(section).table_prunable(),
                "`[{section}]` marked prunable, so the rewrite would carry both spellings"
            );
            // The section holding the unknown key is not a leaf itself.
            assert!(!preserved.contains_leaf(section), "{section}");
        }
    }

    #[test]
    fn config_history_defaults_on_and_can_be_disabled() {
        let config: Config = toml::from_str("[general]\nbackend = \"groq\"\n").unwrap();
        assert!(config.general.history, "history must stay on by default");
        assert!(GeneralConfig::default().history);

        let config: Config =
            toml::from_str("[general]\nbackend = \"groq\"\nhistory = false\n").unwrap();
        assert!(!config.general.history);
        assert!(
            unknown_config_keys("[general]\nbackend = \"groq\"\nhistory = false\n").is_empty(),
            "history must not be reported as an unknown key"
        );
    }

    #[test]
    fn config_validate_unknown_backend() {
        let err = bare_config("nonexistent").validate().unwrap_err();
        assert!(err.to_string().contains("Unknown backend"));
        assert!(err.to_string().contains("openai-compatible-realtime"));
    }

    #[test]
    fn overlay_position_parsing() {
        assert_eq!(
            OverlayPosition::parse("top-left"),
            Some(OverlayPosition::TopLeft)
        );
        assert_eq!(
            OverlayPosition::parse(" Top-Middle "),
            Some(OverlayPosition::TopCenter)
        );
        assert_eq!(
            OverlayPosition::parse("bottom-middle"),
            Some(OverlayPosition::BottomCenter)
        );
        assert_eq!(OverlayPosition::parse("middle"), None);
        for p in [
            OverlayPosition::BottomLeft,
            OverlayPosition::BottomCenter,
            OverlayPosition::BottomRight,
            OverlayPosition::TopLeft,
            OverlayPosition::TopCenter,
            OverlayPosition::TopRight,
        ] {
            assert_eq!(OverlayPosition::parse(p.as_str()), Some(p));
        }
    }

    #[test]
    fn config_validate_warns_unknown_overlay_position() {
        let mut config = validatable_config("groq");
        config.overlay = Some(OverlayConfig {
            position: "upper-left".to_string(),
            ..OverlayConfig::default()
        });
        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("[overlay] position = \"upper-left\"")),
            "{warnings:?}"
        );
        assert_eq!(
            config.overlay.unwrap().position(),
            OverlayPosition::BottomCenter
        );

        let mut config = validatable_config("groq");
        config.overlay = Some(OverlayConfig {
            position: "top-right".to_string(),
            ..OverlayConfig::default()
        });
        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .all(|w| !w.message.contains("[overlay] position")),
            "{warnings:?}"
        );
    }

    #[test]
    fn config_validate_accepts_paste_for_batch_and_streaming_dictation() {
        for backend in [
            "groq",
            "deepgram-streaming",
            "openai-realtime",
            "openai-compatible-realtime",
            "local-whisper",
            "local-transcribe",
        ] {
            let mut config = validatable_config(backend);
            config.input.paste = true;
            let warnings = config
                .validate()
                .unwrap_or_else(|e| panic!("{backend}: {e}"));
            assert!(
                warnings
                    .iter()
                    .all(|w| !w.message.contains("[input] paste")),
                "{backend}: {warnings:?}"
            );
        }
    }

    /// `clipboard_only` never types or pastes, so `paste` and
    /// `clipboard_fallback` beside it do nothing, and each warns naming the
    /// key that overrode it. On its own it overrides nothing and stays quiet:
    /// these warnings are about ignored keys, not about the mode.
    #[test]
    fn config_validate_warns_about_keys_clipboard_only_ignores() {
        for (input, ignored) in [
            (
                InputConfig {
                    paste: true,
                    clipboard_only: true,
                    ..Default::default()
                },
                Some("[input] paste = true is ignored"),
            ),
            (
                InputConfig {
                    clipboard_fallback: true,
                    clipboard_only: true,
                    ..Default::default()
                },
                Some("[input] clipboard_fallback = true is ignored"),
            ),
            (
                InputConfig {
                    clipboard_only: true,
                    ..Default::default()
                },
                None,
            ),
        ] {
            let mut config = keyed_groq_config();
            config.input = input;
            let warnings = config.validate().unwrap();
            let Some(ignored) = ignored else {
                assert!(
                    warnings.iter().all(|w| !w.message.contains("is ignored")),
                    "clipboard_only alone overrides nothing and must not warn: {warnings:?}"
                );
                continue;
            };
            let warning = warnings
                .iter()
                .find(|w| w.message.contains(ignored))
                .unwrap_or_else(|| panic!("expected {ignored:?}, got: {warnings:?}"));
            assert!(
                warning.message.contains("clipboard_only = true"),
                "the warning must name the key that overrode it: {}",
                warning.message
            );
        }
    }

    /// The sentences of `message` that tell the user where to go.
    ///
    /// Every recommendation in this file opens with an imperative verb, and
    /// the set is small enough to enumerate: "Switch ...", "Use ...", "Trim
    /// ...". A warning can describe a backend without recommending it.
    /// Only the advice is checked by [`assert_no_stub_backend_advice`].
    ///
    /// A new recommendation opening with a verb not listed here does not slip
    /// through silently: the caller asserts it found at least one sentence, so
    /// the omission fails the test that guards the message.
    fn recommendation_sentences(message: &str) -> Vec<&str> {
        message
            .split_terminator('.')
            .map(str::trim)
            .filter(|sentence| {
                ["Switch", "Use ", "Trim"]
                    .iter()
                    .any(|verb| sentence.starts_with(verb))
            })
            .collect()
    }

    /// `local-vosk` and `local-parakeet` parse as valid config but their
    /// `transcribe()` bails with "not yet implemented", so a warning that
    /// tells the user to switch to one trades a no-op setting for dictation
    /// that does not work at all. No warning may recommend them.
    ///
    /// `local-whisper` is the third name no warning may send the user to, for
    /// a different reason. It is a real backend in the default build, but the
    /// `whisrs-linux-{x86_64,aarch64}-minimal` release artifacts are built
    /// `--no-default-features --features tray,overlay,hooks,recording,mcp,opus` (see
    /// `.github/workflows/release.yml`), and in those binaries the stub that
    /// stands in for it bails with "local-whisper feature not enabled". Half
    /// the artifacts this project ships cannot act on the advice, and the
    /// warning has no way to tell which binary it is running in.
    /// `local-transcribe` is left out of the same builds, so it is the fourth;
    /// a sentence may still name its `[local-transcribe]` section, which only
    /// a user already on it is told to change.
    ///
    /// Checked per recommendation sentence rather than over the whole message,
    /// because unlike the two stubs, local-whisper and local-transcribe are
    /// legitimately *described* by some of the warnings this helper guards.
    fn assert_no_stub_backend_advice(message: &str) {
        for stub in ["local-vosk", "local-parakeet"] {
            assert!(
                !message.contains(stub),
                "{stub} is an unimplemented stub — recommending it breaks dictation \
                 outright: {message}"
            );
        }

        let recommendations = recommendation_sentences(message);
        assert!(
            !recommendations.is_empty(),
            "every warning guarded by this helper has to end somewhere the user can go, and \
             this one has no sentence opening with a verb recommendation_sentences knows. \
             Either the message lost its way out, or it found a new way to phrase one and \
             that verb has to be added there — leaving it unlisted would make this check \
             silently stop applying: {message}"
        );
        for sentence in recommendations {
            assert!(
                !sentence.contains("local-whisper"),
                "local-whisper is inert in the minimal release artifacts, which ship with \
                 --no-default-features: recommending it hands half the users a backend that \
                 bails with \"local-whisper feature not enabled\". Name groq, openai or \
                 asr-sidecar instead: {sentence}"
            );
            assert!(
                !sentence
                    .replace("[local-transcribe]", "")
                    .contains("local-transcribe"),
                "local-transcribe is left out of the minimal release artifacts too: name \
                 groq, openai or asr-sidecar instead: {sentence}"
            );
        }
    }

    /// [`assert_no_stub_backend_advice`], tightened for the messages
    /// [`Config::inert_prompt_warnings`] builds: there `local-whisper` is
    /// banned from the *whole* message, not only from the sentences
    /// [`recommendation_sentences`] recognises as recommendations.
    ///
    /// The sentence scoping is a hole as soon as it is the only check. It
    /// finds recommendations by their opening verb, so a sentence that
    /// recommends without one of those verbs is not a recommendation as far
    /// as it is concerned: appending "You can also run local-whisper
    /// offline." to any of these messages left the whole suite green, because
    /// the new sentence opened with none of the listed verbs and the message
    /// still carried a qualifying `Switch ...` sentence, so the non-empty
    /// assertion was satisfied too. Widening the verb list only moves the
    /// hole — the next phrasing is one sentence away.
    ///
    /// These messages can afford the flat ban because none of them has any
    /// business naming `local-whisper` at all: they are about `[general]
    /// prompt` and `[general] vocabulary` on backends that drop them, and
    /// local-whisper is neither the subject nor an admissible destination.
    /// The `[general] llm_post_process` warning can name local-whisper
    /// when it is the selected backend, so it keeps the looser helper.
    fn assert_inert_prompt_advice_is_reachable(message: &str) {
        assert_no_stub_backend_advice(message);
        assert!(
            !message.contains("local-whisper"),
            "local-whisper is inert in the minimal release artifacts, which ship with \
             --no-default-features, and nothing in an inert-prompt warning needs to name it: \
             any mention at all reads as a way out, and it bails with \"local-whisper feature \
             not enabled\" for half the users we ship to. Name groq, openai or asr-sidecar \
             instead: {message}"
        );
    }

    #[test]
    fn config_parse_vibevoice_alias() {
        let config: Config = toml::from_str(
            r#"
            [general]
            backend = "vibevoice"

            [vibevoice]
            url = "http://127.0.0.1:8765/transcribe"
            model = "microsoft/VibeVoice-ASR-HF"
            "#,
        )
        .unwrap();

        assert!(config.validate().is_ok());
        assert!(config.asr_sidecar.is_some());
    }

    /// A deepgram config on `model` with the given vocabulary terms.
    fn deepgram_config_with_vocabulary(model: &str, vocabulary: &[String]) -> Config {
        let mut config: Config = toml::from_str("").expect("empty config uses defaults");
        config.general.backend = "deepgram".to_string();
        config.general.vocabulary = vocabulary.to_vec();
        config.deepgram = Some(DeepgramConfig {
            api_key: "test-key".to_string(),
            model: model.to_string(),
            ..Default::default()
        });
        config
    }

    /// `[deepgram] paragraphs` warns with `deepgram-streaming`, whose live
    /// socket returns none, and nowhere else: the REST backend sends it, and
    /// a section left behind on another backend is not that backend's.
    #[test]
    fn config_validate_warns_paragraphs_only_with_the_streaming_backend() {
        for (backend, warns) in [
            ("deepgram-streaming", true),
            ("deepgram", false),
            ("groq", false),
        ] {
            let mut config = keyed_groq_config();
            config.general.backend = backend.to_string();
            config.deepgram = Some(DeepgramConfig {
                api_key: "test-key".to_string(),
                paragraphs: true,
                ..Default::default()
            });
            let warnings = config
                .validate()
                .unwrap_or_else(|e| panic!("{backend}: {e}"));
            let warning = warnings.iter().find(|w| w.message.contains("paragraphs"));
            assert_eq!(warning.is_some(), warns, "{backend}: {warnings:?}");
            if let Some(warning) = warning {
                assert!(
                    warning.message.contains("deepgram-streaming"),
                    "{backend}: the warning must name the backend: {}",
                    warning.message
                );
            }
        }
    }

    /// A pre-Nova-3 deepgram model takes no keyterm, so a vocabulary on it
    /// warns, naming the model: the backend drops the terms at `debug!`,
    /// which the daemon's default `info` filter hides, so it is said once at
    /// load. Nova-3, an empty vocabulary, and a `[deepgram]` section left
    /// behind on another backend (`whisrs setup` writes one, and it stays
    /// when the user switches) have nothing to warn about.
    #[test]
    fn config_validate_warns_vocabulary_ignored_only_on_a_pre_nova3_deepgram_model() {
        let rows: [(&str, &str, &[&str], bool); 4] = [
            ("deepgram", "nova-2", &["whisrs", "Hyprland"], true),
            ("deepgram", "nova-3", &["whisrs"], false),
            ("deepgram", "nova-2", &[], false),
            ("groq", "nova-2", &["whisrs", "Hyprland"], false),
        ];
        for (backend, model, vocabulary, warns) in rows {
            let vocabulary: Vec<String> = vocabulary.iter().map(|t| t.to_string()).collect();
            let mut config = deepgram_config_with_vocabulary(model, &vocabulary);
            if backend == "groq" {
                config.general.backend = backend.to_string();
                config.groq = Some(GroqConfig {
                    api_key: "test-key".to_string(),
                    model: default_groq_model(),
                });
            }
            let row = format!("{backend} on {model} with {vocabulary:?}");
            let warnings = config.validate().unwrap_or_else(|e| panic!("{row}: {e}"));
            let warning = warnings.iter().find(|w| w.message.contains("vocabulary"));
            if !warns {
                assert!(
                    warning.is_none(),
                    "{row}: nothing to warn about: {warnings:?}"
                );
                continue;
            }
            let warning = warning.unwrap_or_else(|| panic!("{row} must warn: {warnings:?}"));
            assert!(
                warning.message.contains(model),
                "{row}: the warning must name the model: {}",
                warning.message
            );
            assert!(
                warning.message.contains("ignored") || warning.message.contains("dropped"),
                "{row}: the warning must say the terms do not reach Deepgram: {}",
                warning.message
            );
        }
    }

    #[test]
    fn config_validate_warns_when_vocabulary_exceeds_the_keyterm_budget() {
        // An unbounded vocabulary builds an oversized request URI and
        // Deepgram's edge answers a bare 400 that never mentions it.
        let vocabulary: Vec<String> = (0..1000).map(|i| format!("term{i:04}")).collect();
        let config = deepgram_config_with_vocabulary("nova-3", &vocabulary);
        let warnings = config.validate().unwrap();
        let warning = warnings
            .iter()
            .find(|w| w.message.contains("vocabulary"))
            .unwrap_or_else(|| panic!("an oversized vocabulary must warn: {warnings:?}"));
        let fitting = deepgram::effective_keyterms(&vocabulary).len();
        assert!(
            warning.message.contains(&format!(
                "{fitting} of {} usable term(s) reach",
                vocabulary.len()
            )),
            "the warning must name how many terms are actually sent ({fitting}): {}",
            warning.message
        );
        // All three limits, spelled with their units — a bare `contains("200")`
        // would be satisfied by the term count itself.
        assert!(
            warning.message.contains(&format!(
                "{} bytes of query string",
                deepgram::KEYTERM_QUERY_BUDGET_BYTES
            )),
            "the warning must name the byte budget: {}",
            warning.message
        );
        assert!(
            warning
                .message
                .contains(&format!("{} terms and", deepgram::KEYTERM_MAX_TERMS)),
            "the warning must name the term cap: {}",
            warning.message
        );
        assert!(
            warning.message.contains(&format!(
                "{} words per request",
                deepgram::KEYTERM_MAX_WORDS
            )),
            "the warning must name the word cap: {}",
            warning.message
        );
    }

    /// The term count `Config::validate` advertises, parsed back out of its
    /// warning text.
    ///
    /// The whole point of the warning is that the number it names is the number
    /// of `keyterm` params the request carries. Reading it back out of the
    /// message is what lets a test compare the two, rather than compare
    /// `effective_keyterms` against itself.
    fn advertised_keyterm_count(warnings: &[ConfigWarning]) -> Option<usize> {
        let message = &warnings
            .iter()
            .find(|w| w.message.starts_with("[general] vocabulary: "))?
            .message;
        message
            .trim_start_matches("[general] vocabulary: ")
            .split(' ')
            .next()?
            .parse()
            .ok()
    }

    #[test]
    fn config_validate_advertises_the_count_that_goes_on_the_wire() {
        // The no-drift invariant, in every shape that trips a different limit.
        let cases: Vec<(&str, Vec<String>)> = vec![
            // Byte-budget-bound: 12-byte terms cost 21 B each on the wire, so
            // the 4096-byte budget stops them at 195, before the term cap.
            (
                "byte budget",
                (0..1000).map(|i| format!("term{i:08}")).collect(),
            ),
            // Term-cap-bound: terms short enough that 200 of them use barely
            // half the byte budget.
            ("term cap", (0..500).map(|i| format!("t{i:03}")).collect()),
            // Word-cap-bound: three words each, so 300 words arrives at 100
            // terms, well before the byte budget's 195.
            ("word cap", vec!["ab cd ef".to_string(); 400]),
            // Blanks interleaved: blanks are not terms and must cost nothing.
            (
                "blanks interleaved",
                (0..1000)
                    .flat_map(|i| ["   ".to_string(), format!("term{i:04}")])
                    .collect(),
            ),
            // One oversized term first: it must be skipped, not fatal.
            (
                "long term first",
                vec![
                    "x".repeat(5000),
                    "whisrs".to_string(),
                    "Hyprland".to_string(),
                ],
            ),
        ];

        for (label, vocabulary) in cases {
            let config = deepgram_config_with_vocabulary("nova-3", &vocabulary);
            let warnings = config.validate().expect("a keyed deepgram config is valid");
            let advertised = advertised_keyterm_count(&warnings).unwrap_or_else(|| {
                panic!("{label}: a truncated vocabulary must warn: {warnings:?}")
            });
            let on_wire = deepgram::effective_keyterms(&config.general.vocabulary).len();
            assert_eq!(
                advertised, on_wire,
                "{label}: validate advertised {advertised} but the request carries {on_wire}"
            );
        }
    }

    #[test]
    fn a_missing_deepgram_section_answers_like_an_empty_one() {
        // `[deepgram]` is optional, and without it the model and the
        // formatting are an empty section's serde defaults. The default model
        // (nova-3) supports keyterm, so an absent section must not produce
        // the "vocabulary is ignored" warning. Goes through the warning
        // builder rather than `validate` because `validate` rejects a deepgram
        // backend with no section and no `WHISRS_DEEPGRAM_API_KEY` before it
        // gets here.
        let mut config = deepgram_config_with_vocabulary("nova-3", &["whisrs".to_string()]);
        config.deepgram = None;
        let empty: Config = toml::from_str("[deepgram]\n").expect("an empty section parses");
        assert_eq!(config.deepgram_model(), default_deepgram_model());
        assert_eq!(config.deepgram_format(), empty.deepgram_format());
        let warnings = config.deepgram_keyterm_warnings("deepgram");
        assert!(
            warnings.is_empty(),
            "the default model supports keyterm; nothing to warn about: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_zero_silence_timeout() {
        let mut config = keyed_groq_config();
        config.general.silence_timeout_ms = 0;
        let warnings = config.validate().unwrap();
        let zero: Vec<&str> = warnings
            .iter()
            .map(|w| w.message.as_str())
            .filter(|m| m.contains("silence_timeout_ms"))
            .collect();
        // 0 turns auto-stop off, and the warning says so.
        assert_eq!(
            zero,
            [
                "[general] silence_timeout_ms is 0, so auto-stop is off: dictation, command mode, \
                 [[llm_commands]] and agent turns stop only on a second press"
            ]
        );
    }

    /// `[audio] vad`: earshot by default, `rms` in any case, and an unknown
    /// value warns once and uses earshot. The key is known, so it is never
    /// reported as unknown.
    #[test]
    fn audio_vad_default_rms_and_unknown() {
        let config: Config = toml::from_str("[general]\nbackend = \"groq\"\n").unwrap();
        assert_eq!(config.audio.vad, "earshot");
        assert_eq!(config.audio.vad(), Vad::Earshot);
        let rms = "[audio]\nvad = \" RMS \"\n";
        let config: Config = toml::from_str(rms).unwrap();
        assert_eq!(config.audio.vad(), Vad::Rms);
        assert!(unknown_config_keys(rms).is_empty());

        let vad_warnings = |config: &Config| -> Vec<String> {
            config
                .validate()
                .unwrap()
                .into_iter()
                .map(|w| w.message)
                .filter(|m| m.contains("[audio] vad"))
                .collect()
        };
        let mut config = validatable_config("groq");
        assert!(vad_warnings(&config).is_empty());
        config.audio.vad = "silero".to_string();
        assert_eq!(config.audio.vad(), Vad::Earshot);
        let warnings = vad_warnings(&config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("\"silero\"") && warnings[0].contains("using \"earshot\""),
            "{}",
            warnings[0]
        );
        config.audio.vad = "rms".to_string();
        assert!(vad_warnings(&config).is_empty());

        assert_eq!(parse_vad(vad_name(Vad::Earshot)), Some(Vad::Earshot));
        assert_eq!(parse_vad(vad_name(Vad::Rms)), Some(Vad::Rms));
        assert_eq!(AudioConfig::default().vad(), Vad::Earshot);
    }

    /// `[audio] upload_format`: wav by default, opus in any case (WAV in a
    /// build without the `opus` feature, with a warning), and an unknown value
    /// warns and uses wav. Opus with a backend that uploads no file warns.
    #[test]
    fn audio_upload_format_default_opus_and_unknown() {
        let config: Config = toml::from_str("[general]\nbackend = \"groq\"\n").unwrap();
        assert_eq!(config.audio.upload_format, "wav");
        assert_eq!(config.audio.upload_codec(), UploadCodec::Wav);
        let opus = "[audio]\nupload_format = \" Opus \"\n";
        assert!(unknown_config_keys(opus).is_empty());

        let warnings = |config: &Config| -> Vec<String> {
            config
                .validate()
                .unwrap()
                .into_iter()
                .map(|w| w.message)
                .filter(|m| m.contains("[audio] upload_format"))
                .collect()
        };
        let built = cfg!(feature = "opus");
        let opus = if built {
            UploadCodec::Opus
        } else {
            UploadCodec::Wav
        };
        // (backend, value, codec sent, warning expected)
        for (backend, value, codec, warns) in [
            ("groq", "wav", UploadCodec::Wav, false),
            ("groq", " Opus ", opus, !built),
            ("groq", "flac", UploadCodec::Wav, true),
            ("deepgram", "opus", opus, !built),
            ("deepgram-streaming", "opus", opus, true),
            ("deepgram-streaming", "wav", UploadCodec::Wav, false),
        ] {
            let mut config = validatable_config(backend);
            config.audio.upload_format = value.to_string();
            assert_eq!(config.audio.upload_codec(), codec, "{backend} {value:?}");
            let warnings = warnings(&config);
            assert_eq!(warnings.len(), usize::from(warns), "{backend} {value:?}");
            if built && warns && value == "opus" {
                assert!(
                    warnings[0].contains(&format!("backend = \"{backend}\""))
                        && warnings[0].ends_with("deepgram, groq, openai, asr-sidecar."),
                    "{}",
                    warnings[0]
                );
            }
        }

        for codec in [UploadCodec::Wav, UploadCodec::Opus] {
            assert_eq!(parse_upload_format(upload_format_name(codec)), Some(codec));
        }
    }

    /// `[openai-compatible-realtime]` is checked whole: a URL that is set and
    /// ws:// or wss://, a known profile and a known turn detection.
    #[test]
    fn config_validate_checks_the_openai_compatible_realtime_section() {
        const WS: &str = "ws://localhost:1234/realtime";
        for (url, profile, turn_detection, error) in [
            (WS, "lemonade", "server-vad", None),
            (WS, "llamacpp", "server-vad", None),
            (" ", "lemonade", "server-vad", Some("WebSocket URL")),
            (
                "http://localhost:1234/realtime",
                "lemonade",
                "server-vad",
                Some("ws:// or wss://"),
            ),
            (WS, "bogus", "server-vad", Some("profile is invalid")),
            (WS, "lemonade", "bogus", Some("turn detection is invalid")),
        ] {
            let mut config = bare_config("openai-compatible-realtime");
            config.openai_compatible_realtime = Some(OpenAiCompatibleRealtimeConfig {
                url: url.to_string(),
                model: "Whisper-Tiny".to_string(),
                profile: profile.to_string(),
                turn_detection: turn_detection.to_string(),
                api_key: None,
            });
            let row = format!("url {url:?}, profile {profile}, turn_detection {turn_detection}");
            match error {
                None => {
                    config.validate().unwrap_or_else(|e| panic!("{row}: {e}"));
                }
                Some(needle) => {
                    let err = config.validate().expect_err(&row).to_string();
                    assert!(err.contains(needle), "{row}: {err}");
                }
            }
        }
    }

    /// `[local-transcribe]` is checked against the catalog and the build:
    /// a model that is neither a catalog id nor a full path, `device =
    /// "gpu"` without a GPU backend, and a language no catalog model (or not
    /// the chosen one) takes are errors that name the way out; a model file
    /// that is not there warns. A `.gguf` of the user's own has its file
    /// checked, and neither its languages nor the prompt warning: a catalog
    /// model takes no prompt, one's own may.
    #[test]
    fn config_validate_checks_the_local_transcribe_section() {
        use TranscribeDevice::{Auto, Cpu, Gpu};
        const OWN: &str = "/nonexistent/whisrs-test/own.gguf";
        // Ok(Some(path)): valid, with the missing-file warning naming path.
        type Expect = Result<Option<&'static str>, &'static [&'static str]>;
        let gpu: Expect = if GPU_BUILD {
            Ok(Some(OWN))
        } else {
            Err(&["device = \"gpu\"", "built without a GPU backend"])
        };
        let rows: [(Option<&str>, TranscribeDevice, &str, Expect); 11] = [
            (
                Some("cohere-3"),
                Auto,
                "en",
                Err(&[
                    "model = \"cohere-3\" is neither a catalog model nor a full path",
                    "parakeet-unified-en, cohere-2-nano, parakeet-v3, cohere-2",
                ]),
            ),
            (
                Some("models/own.gguf"),
                Auto,
                "en",
                Err(&["model = \"models/own.gguf\" is neither a catalog model nor a full path"]),
            ),
            (Some(OWN), Gpu, "en", gpu),
            (
                None,
                Auto,
                "tr",
                Err(&["language = \"tr\"", "backend = \"local-whisper\""]),
            ),
            (
                Some("parakeet-unified-en"),
                Auto,
                "de",
                Err(&[
                    "model = \"parakeet-unified-en\" does not take [general] language = \"de\"",
                    "cohere-2-nano, parakeet-v3 or cohere-2, which take it",
                ]),
            ),
            (
                Some("cohere-2"),
                Auto,
                "uk",
                Err(&["parakeet-v3, which takes it"]),
            ),
            (
                Some("cohere-2"),
                Auto,
                "tr",
                Err(&["backend = \"local-whisper\""]),
            ),
            (Some("parakeet-unified-en"), Cpu, "auto", Ok(None)),
            (Some("parakeet-v3"), Auto, "pt-BR", Ok(None)),
            (None, Auto, "de", Ok(None)),
            (Some(OWN), Cpu, "tr", Ok(Some(OWN))),
        ];
        for (model, device, language, expect) in rows {
            let mut config = bare_config("local-transcribe");
            config.general.language = language.to_string();
            config.general.prompt = Some("Transcribe technical dictation.".to_string());
            config.local_transcribe = Some(LocalTranscribeConfig {
                model: model.map(str::to_string),
                device,
            });
            let row = format!("model {model:?}, device {device:?}, language {language}");
            let warnings = match expect {
                Err(needles) => {
                    let err = config.validate().expect_err(&row).to_string();
                    for needle in needles {
                        assert!(err.contains(needle), "{row}: {err}");
                    }
                    continue;
                }
                Ok(missing) => {
                    let warnings: Vec<String> = config
                        .validate()
                        .unwrap_or_else(|e| panic!("{row}: {e}"))
                        .into_iter()
                        .map(|w| w.message)
                        .collect();
                    if let Some(path) = missing {
                        assert!(
                            warnings
                                .iter()
                                .any(|w| w.contains("model file not found") && w.contains(path)),
                            "{row}: {warnings:?}"
                        );
                    }
                    warnings
                }
            };
            let catalog = model.is_none_or(|m| find_transcribe_model(m).is_some());
            assert_eq!(
                warnings
                    .iter()
                    .any(|w| w.contains("[general] prompt is ignored")),
                catalog,
                "{row}: {warnings:?}"
            );
        }
    }

    /// A section of a backend that needs no key counts as configured, and
    /// local-transcribe needs none.
    #[test]
    fn has_any_backend_configured_counts_keyless_sections() {
        for section in [
            "[openai-compatible-realtime]\nurl = \"ws://localhost:1234/realtime\"\n",
            "[local-transcribe]\n",
            "[general]\nbackend = \"local-transcribe\"\n",
        ] {
            let config: Config = toml::from_str(section).unwrap();
            assert!(config.has_any_backend_configured(), "{section}");
        }
    }

    /// Each mistake in `[[llm_commands]]` warns: entries with no `[llm]` to
    /// run them, two entries with one name, a hotkey that does not parse.
    #[test]
    fn config_validate_warns_about_each_llm_command_mistake() {
        for (llm, llm_commands, needle) in [
            (
                None,
                vec![llm_command("translate-de", "Super+Shift+T")],
                "no [llm] section",
            ),
            (
                Some(llm::LlmConfig::default()),
                vec![
                    llm_command("dup", "Super+Shift+T"),
                    llm_command("dup", "Super+Shift+T"),
                ],
                "duplicate name",
            ),
            (
                Some(llm::LlmConfig::default()),
                vec![llm_command("translate-de", "NotAKey")],
                "invalid hotkey",
            ),
        ] {
            let mut config = keyed_groq_config();
            config.llm = llm;
            config.llm_commands = llm_commands;
            let warnings = config.validate().unwrap();
            assert!(
                warnings.iter().any(|w| w.message.contains(needle)),
                "expected {needle:?}, got: {warnings:?}"
            );
        }
    }

    /// Minimal valid config for the given backend, with every backend
    /// section populated so validate()'s hard checks pass. Tests mutate the
    /// fields they exercise.
    fn validatable_config(backend: &str) -> Config {
        Config {
            general: GeneralConfig {
                backend: backend.to_string(),
                ..Default::default()
            },
            audio: Default::default(),
            input: Default::default(),
            deepgram: Some(DeepgramConfig {
                api_key: "test-key".to_string(),
                model: default_deepgram_model(),
                ..Default::default()
            }),
            groq: Some(GroqConfig {
                api_key: "test-key".to_string(),
                model: "whisper-large-v3-turbo".to_string(),
            }),
            openai: Some(OpenAiConfig {
                api_key: "test-key".to_string(),
                model: default_openai_model(),
                languages: Vec::new(),
            }),
            local_whisper: None,
            local_vosk: None,
            local_parakeet: None,
            local_transcribe: None,
            asr_sidecar: None,
            openai_compatible_realtime: Some(OpenAiCompatibleRealtimeConfig {
                url: "ws://localhost:1234/realtime".to_string(),
                model: "Whisper-Tiny".to_string(),
                profile: "lemonade".to_string(),
                turn_detection: "server-vad".to_string(),
                api_key: None,
            }),
            llm: Some(llm::LlmConfig::default()),
            hotkeys: None,
            hooks: None,
            llm_commands: Vec::new(),
            agents: Vec::new(),
            agent_overlay: None,
            replacements: BTreeMap::new(),
            profile_services: BTreeMap::new(),
            recording: None,
            overlay: None,
            tts: None,
        }
    }

    /// The config a file with no sections loads to, on `backend`: every
    /// section at its default or absent.
    fn bare_config(backend: &str) -> Config {
        let mut config: Config = toml::from_str("").expect("empty config uses defaults");
        config.general.backend = backend.to_string();
        config
    }

    /// [`bare_config`] on groq with a `[groq]` key, so validation passes:
    /// a groq config with nothing else in it.
    fn keyed_groq_config() -> Config {
        let mut config = bare_config("groq");
        config.groq = Some(GroqConfig {
            api_key: "test-key".to_string(),
            model: "whisper-large-v3-turbo".to_string(),
        });
        config
    }

    fn llm_command(name: &str, hotkey: &str) -> llm::LlmCommandConfig {
        llm::LlmCommandConfig {
            name: name.to_string(),
            hotkey: hotkey.to_string(),
            set_hotkey: None,
            instruction: "Translate to German.".to_string(),
        }
    }

    /// Two bindings of one combo warn once, naming both sides: across
    /// sections, between entries spelled differently (the listener matches
    /// parsed bindings, not strings), within `[hotkeys]` ("Meta" is "Super"),
    /// and against an agent.
    #[test]
    fn config_validate_warns_hotkey_collisions_naming_both_sides() {
        for (what, hotkeys, llm_commands, agents, sides) in [
            (
                "across sections",
                Some(HotkeyConfig {
                    toggle: Some("Super+Shift+T".to_string()),
                    ..Default::default()
                }),
                vec![llm_command("german", "Super+Shift+T")],
                vec![],
                ["[hotkeys] toggle", "llm_commands 'german' hotkey"],
            ),
            (
                "between llm_commands, case and order differing",
                None,
                vec![
                    llm_command("german", "Super+Shift+T"),
                    llm_command("summarize", "shift+super+t"),
                ],
                vec![],
                [
                    "llm_commands 'german' hotkey",
                    "llm_commands 'summarize' hotkey",
                ],
            ),
            (
                "within [hotkeys], Meta for Super",
                Some(HotkeyConfig {
                    toggle: Some("Super+D".to_string()),
                    speak: Some("Meta+D".to_string()),
                    ..Default::default()
                }),
                vec![],
                vec![],
                ["[hotkeys] toggle", "[hotkeys] speak"],
            ),
            (
                "hold against toggle",
                Some(HotkeyConfig {
                    toggle: Some("ScrollLock".to_string()),
                    hold: Some("scrolllock".to_string()),
                    ..Default::default()
                }),
                vec![],
                vec![],
                ["[hotkeys] toggle", "[hotkeys] hold"],
            ),
            (
                "against an agent",
                Some(HotkeyConfig {
                    toggle: Some("Super+Shift+J".to_string()),
                    ..Default::default()
                }),
                vec![],
                vec![agent_entry("jarvis", Some("shift+super+j"))],
                ["[hotkeys] toggle", "agents 'jarvis' hotkey"],
            ),
        ] {
            let mut config = validatable_config("groq");
            config.hotkeys = hotkeys;
            config.llm_commands = llm_commands;
            config.agents = agents;
            let warnings = config.validate().unwrap();
            let warning = warnings
                .iter()
                .find(|w| w.message.contains("duplicate hotkey binding"))
                .unwrap_or_else(|| panic!("{what}: expected a warning, got: {warnings:?}"));
            for side in sides {
                assert!(
                    warning.message.contains(side),
                    "{what}: the warning must name {side}: {}",
                    warning.message
                );
            }
        }
    }

    /// An `[[agents]]` entry in a dir that exists (the crate root).
    fn agent_entry(name: &str, hotkey: Option<&str>) -> crate::agent::AgentConfig {
        crate::agent::AgentConfig {
            name: name.to_string(),
            hotkey: hotkey.map(str::to_string),
            new_session_hotkey: None,
            harness: "claude".to_string(),
            dir: env!("CARGO_MANIFEST_DIR").to_string(),
            permissions: "auto".to_string(),
            command: None,
            args: Vec::new(),
            reply_instruction: None,
            feedback: "brief".to_string(),
        }
    }

    /// `new_session_hotkey` takes part in the clash check: against another
    /// binding, and against the agent's own `hotkey`.
    #[test]
    fn config_validate_warns_agent_new_session_hotkey_clashes() {
        let clashes = |config: &Config| -> Vec<String> {
            config
                .validate()
                .unwrap()
                .into_iter()
                .map(|w| w.message)
                .filter(|m| m.contains("duplicate hotkey binding"))
                .collect()
        };
        let mut config = validatable_config("groq");
        config.hotkeys = Some(HotkeyConfig {
            speak: Some("Super+Shift+N".to_string()),
            ..Default::default()
        });
        let mut jarvis = agent_entry("jarvis", Some("Super+Shift+J"));
        jarvis.new_session_hotkey = Some("shift+super+n".to_string());
        config.agents = vec![jarvis.clone()];
        let found = clashes(&config);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("[hotkeys] speak")
                && found[0].contains("agents 'jarvis' new_session_hotkey"),
            "{}",
            found[0]
        );

        config.hotkeys = None;
        jarvis.new_session_hotkey = Some("Super+Shift+J".to_string());
        config.agents = vec![jarvis.clone()];
        let found = clashes(&config);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("agents 'jarvis' hotkey")
                && found[0].contains("agents 'jarvis' new_session_hotkey"),
            "{}",
            found[0]
        );

        jarvis.new_session_hotkey = Some("Super+Shift+N".to_string());
        config.agents = vec![jarvis];
        assert!(clashes(&config).is_empty());
    }

    #[test]
    fn config_validate_reports_skipped_agents_and_their_hotkeys_bind_nothing() {
        let mut config = validatable_config("groq");
        config.hotkeys = Some(HotkeyConfig {
            toggle: Some("Super+Shift+J".to_string()),
            ..Default::default()
        });
        let mut missing_dir = agent_entry("ghost", Some("Super+Shift+J"));
        missing_dir.dir = "/definitely/not/here".to_string();
        config.agents = vec![missing_dir];
        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("'ghost' is skipped")),
            "{warnings:?}"
        );
        // A skipped entry's hotkey is never bound, so it clashes with nothing.
        assert!(
            warnings
                .iter()
                .all(|w| !w.message.contains("duplicate hotkey binding")),
            "{warnings:?}"
        );
    }

    #[test]
    fn config_validate_warns_once_when_agents_cannot_speak() {
        let mut config = validatable_config("groq");
        config.agents = vec![agent_entry("jarvis", None), agent_entry("friday", None)];
        let tts_warnings = |config: &Config| {
            config
                .validate()
                .unwrap()
                .into_iter()
                .filter(|w| w.message.contains("[[agents]] are configured but [tts]"))
                .collect::<Vec<_>>()
        };
        let warnings = tts_warnings(&config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("notifications only"));

        config.general.notify = false;
        let warnings = tts_warnings(&config);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("neither spoken nor shown"));

        config.tts = Some(toml::from_str("enabled = true\nbackend = \"groq\"").unwrap());
        assert!(tts_warnings(&config).is_empty());

        // No agents, no warning.
        config.tts = None;
        config.agents.clear();
        assert!(tts_warnings(&config).is_empty());
    }

    #[test]
    fn warn_once_per_retiring_model_used_on_openai() {
        let check = |config: &Config, model: &str, replacement: &str, date: Option<&str>| {
            let warnings = config.validate().unwrap_or_else(|e| panic!("{model}: {e}"));
            let retirements: Vec<_> = warnings
                .iter()
                .map(|w| &w.message)
                .filter(|msg| msg.contains("stops working on"))
                .collect();
            assert_eq!(
                retirements.len(),
                usize::from(date.is_some()),
                "{model}: {retirements:?}"
            );
            if let Some(date) = date {
                for term in [model, replacement, date] {
                    assert!(
                        retirements[0].contains(term),
                        "{model} needs {term}: {retirements:?}"
                    );
                }
            }
        };
        let mut config = validatable_config("groq");
        config.llm.as_mut().unwrap().model = "gpt-4o-mini".into();
        check(&config, "gpt-4o-mini", "gpt-6-luna", Some("2027-01-14"));
        config.llm.as_mut().unwrap().api_url = "https://example.com/v1/chat/completions".into();
        check(&config, "gpt-4o-mini", "gpt-6-luna", None);

        for (backend, recording, model, date) in [
            ("openai", true, "gpt-4o-mini-transcribe", Some("2027-02-26")),
            (
                "openai-realtime",
                false,
                "gpt-4o-mini-transcribe-2025-03-20",
                Some("2027-01-20"),
            ),
            (
                "groq",
                true,
                "whisper-1",
                cfg!(feature = "recording").then_some("2027-02-26"),
            ),
            ("groq", false, "gpt-4o-transcribe", None),
            ("openai", false, "gpt-transcribe", None),
        ] {
            let mut config = validatable_config(backend);
            config.openai.as_mut().unwrap().model = model.into();
            config.recording = recording.then(|| RecordingConfig {
                backend: Some("openai".into()),
                ..Default::default()
            });
            check(&config, model, "gpt-transcribe", date);
        }
    }

    /// The `[tts] backend = "openai"` shutdown warnings out of `validate()`
    /// or `validate_to_write()`.
    fn openai_tts_retirement_warnings_of(warnings: Vec<ConfigWarning>) -> Vec<String> {
        warnings
            .into_iter()
            .map(|w| w.message)
            .filter(|m| m.contains("[tts] backend = \"openai\" is no longer available"))
            .collect()
    }

    #[test]
    fn invalid_speech_settings_warn_and_fall_back_independently() {
        let mut config = keyed_groq_config();
        for (speed, volume, expected, warning) in [
            (0.5, 0.0, (0.5, 0.0), None),
            (2.0, 1.0, (2.0, 1.0), None),
            (0.0, 0.6, (1.0, 0.6), Some("speed")),
            (2.1, 0.6, (1.0, 0.6), Some("speed")),
            (f32::NAN, 0.6, (1.0, 0.6), Some("speed")),
            (1.5, -0.1, (1.5, 1.0), Some("volume")),
            (1.5, 1.1, (1.5, 1.0), Some("volume")),
            (1.5, f32::NAN, (1.5, 1.0), Some("volume")),
        ] {
            let case = format!("speed={speed}, volume={volume}");
            let tts = config.tts.insert(TtsConfig {
                enabled: true,
                speed,
                volume,
                ..Default::default()
            });
            assert_eq!(
                (tts.playback_speed(), tts.playback_volume()),
                expected,
                "{case}"
            );
            let warnings = config.validate().expect(&case);
            assert_eq!(warnings.len(), usize::from(warning.is_some()), "{case}");
            if let Some(key) = warning {
                assert!(
                    warnings[0].message.contains(&format!("[tts] {key}")),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn config_validate_warns_once_for_enabled_openai_tts() {
        let mut config = validatable_config("groq");
        config.tts = Some(toml::from_str("enabled = true\nbackend = \"openai\"").unwrap());
        let warnings = openai_tts_retirement_warnings_of(config.validate().unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].ends_with("Switch to groq, deepgram or tts-sidecar."),
            "{warnings:?}"
        );

        // The editor's save path warns too: it does not depend on MissingKey.
        let warnings = openai_tts_retirement_warnings_of(config.validate_to_write().unwrap());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    /// An OpenAI `model`, `voice` or `api_key` would be sent to the new
    /// backend, so the advice names the ones set; a blank model or voice is
    /// unset, as `create_backend` reads it.
    #[test]
    fn openai_tts_retirement_warning_names_keys_to_unset() {
        let mut config = validatable_config("groq");
        for (case, extra, tail) in [
            (
                "all three",
                "model = \"tts-1\"\nvoice = \"marin\"\napi_key = \"sk-test\"",
                "tts-sidecar, unset [tts] model, voice and api_key.",
            ),
            (
                "model, blank voice",
                "model = \"tts-1\"\nvoice = \" \"",
                "tts-sidecar, unset [tts] model.",
            ),
            (
                "voice and key",
                "voice = \"marin\"\napi_key = \"sk-test\"",
                "tts-sidecar, unset [tts] voice and api_key.",
            ),
        ] {
            config.tts = Some(
                toml::from_str(&format!("enabled = true\nbackend = \"openai\"\n{extra}")).unwrap(),
            );
            let warnings = openai_tts_retirement_warnings_of(config.validate().unwrap());
            assert_eq!(warnings.len(), 1, "{case}: {warnings:?}");
            assert!(warnings[0].ends_with(tail), "{case}: {warnings:?}");
        }
    }

    #[test]
    fn config_validate_silent_for_disabled_or_other_tts() {
        // With TTS off no backend is built, so a stale section stays quiet.
        let mut config = validatable_config("groq");
        config.tts = Some(toml::from_str("enabled = false\nbackend = \"openai\"").unwrap());
        let warnings = openai_tts_retirement_warnings_of(config.validate().unwrap());
        assert!(warnings.is_empty(), "{warnings:?}");

        for backend in ["groq", "deepgram", "tts-sidecar", "openai-compat"] {
            config.tts =
                Some(toml::from_str(&format!("enabled = true\nbackend = \"{backend}\"")).unwrap());
            let warnings = openai_tts_retirement_warnings_of(config.validate().unwrap());
            assert!(warnings.is_empty(), "{backend}: {warnings:?}");
        }

        config.tts = None;
        let warnings = openai_tts_retirement_warnings_of(config.validate().unwrap());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// `[[agents]]` keys are known keys: no unknown-key warning.
    #[test]
    fn agent_keys_are_not_unknown() {
        let unknown = unknown_config_keys(
            "[[agents]]\nname = \"jarvis\"\nhotkey = \"Super+Shift+J\"\nharness = \"claude\"\n\
             new_session_hotkey = \"Super+Shift+N\"\n\
             dir = \"~/Projects/whisrs\"\npermissions = \"ask\"\ncommand = \"claude\"\n\
             args = [\"--remote-control\", \"jarvis\"]\nreply_instruction = \"Be brief.\"\n",
        );
        assert!(unknown.is_empty(), "{unknown:?}");
        let unknown = unknown_config_keys("[[agents]]\nname = \"jarvis\"\nbogus = 1\n");
        assert_eq!(unknown, vec!["agents[0].bogus".to_string()]);
    }

    /// Every config write (`whisrs setup`, a `whisrs config` save, the
    /// daemon's `[[llm_commands]]` hotkey write) serializes the struct. An
    /// empty `agents` written as `agents = []` made the `[[agents]]` block
    /// pasted from the docs afterwards invalid TOML (a static array cannot be
    /// extended by an array of tables), so the daemon fell back to the
    /// defaults and lost every key and hotkey. Same for `[agent_overlay]`.
    #[test]
    fn agent_sections_can_be_appended_to_a_written_config() {
        const AGENT: &str = "\n[[agents]]\nname = \"jarvis\"\nhotkey = \"Super+Shift+J\"\n\
                             dir = \"~/Projects/whisrs\"\n";
        const OVERLAY: &str = "\n[agent_overlay]\nstyle = \"face\"\n";
        let written = toml::to_string_pretty(&validatable_config("groq")).unwrap();
        let pasted = format!("{written}{AGENT}{OVERLAY}");
        let config: Config = toml::from_str(&pasted).unwrap_or_else(|e| panic!("{e}\n{pasted}"));
        assert_eq!(config.agents.len(), 1);
        assert_eq!(
            config.agent_overlay.unwrap().style(),
            AgentOverlayStyle::Face
        );

        // An entry's unset keys (`args` included) are left out as well.
        let jarvis = agent_entry("jarvis", Some("Super+Shift+J"));
        let entry = toml::to_string(&jarvis).unwrap();
        for unset in ["args", "command", "reply_instruction", "new_session_hotkey"] {
            assert!(!entry.contains(unset), "{unset}: {entry}");
        }
        let overlay = toml::to_string(&AgentOverlayConfig::default()).unwrap();
        assert!(!overlay.contains("enabled"), "{overlay}");

        // A config with an agent reads back the same, and a second pasted
        // entry extends it.
        let mut config = validatable_config("groq");
        config.agents = vec![jarvis];
        config.agent_overlay = Some(AgentOverlayConfig::default());
        let written = toml::to_string_pretty(&config).unwrap();
        let reread: Config = toml::from_str(&written).unwrap();
        assert_eq!(reread.agents, config.agents);
        assert_eq!(reread.agent_overlay, config.agent_overlay);
        let pasted = format!("{written}\n[[agents]]\nname = \"friday\"\ndir = \"/proj\"\n");
        let reread: Config = toml::from_str(&pasted).unwrap_or_else(|e| panic!("{e}\n{pasted}"));
        assert_eq!(reread.agents.len(), 2);
    }

    /// `[agent_overlay]` and `[[agents]] feedback` are known keys.
    #[test]
    fn agent_overlay_and_feedback_keys_are_not_unknown() {
        let toml = "[agent_overlay]\nenabled = true\nstyle = \"face\"\ncorner = \"top-left\"\n\
                    [[agents]]\nname = \"jarvis\"\ndir = \"/proj\"\nfeedback = \"conversational\"\n";
        assert!(unknown_config_keys(toml).is_empty(), "{toml}");
        assert!(unknown_config_keys("[agent_overlay]\n").is_empty());
        let unknown = unknown_config_keys("[agent_overlay]\nstyle = \"orb\"\nbogus = 1\n");
        assert_eq!(unknown, vec!["agent_overlay.bogus".to_string()]);
        let config: Config = toml::from_str(toml).unwrap();
        let overlay = config.agent_overlay.unwrap();
        assert_eq!(overlay.enabled, Some(true));
        assert_eq!(overlay.style(), AgentOverlayStyle::Face);
        assert_eq!(overlay.corner(), AgentOverlayCorner::TopLeft);
        assert_eq!(config.agents[0].feedback, "conversational");
    }

    #[test]
    fn agent_overlay_defaults_follow_the_overlay_switch() {
        let config: Config = toml::from_str("[agent_overlay]\n").unwrap();
        let overlay = config.agent_overlay.unwrap();
        assert_eq!(overlay, AgentOverlayConfig::default());
        assert_eq!(overlay.style(), AgentOverlayStyle::Orb);
        assert_eq!(overlay.corner(), AgentOverlayCorner::BottomRight);
        assert!(!overlay.enabled(false) && overlay.enabled(true));
        let off = AgentOverlayConfig {
            enabled: Some(false),
            ..Default::default()
        };
        assert!(!off.enabled(true));
        // Without the section, and for an entry without `feedback`.
        let config: Config =
            toml::from_str("[[agents]]\nname = \"jarvis\"\ndir = \"/proj\"\n").unwrap();
        assert!(config.agent_overlay.is_none());
        assert_eq!(config.agents[0].feedback, "brief");
        for corner in ["bottom-right", "bottom-left", "top-right", "top-left"] {
            assert_eq!(
                AgentOverlayCorner::parse(corner).map(AgentOverlayCorner::as_str),
                Some(corner)
            );
        }
        assert_eq!(
            AgentOverlayCorner::parse(" Top-Right "),
            Some(AgentOverlayCorner::TopRight)
        );
        assert_eq!(
            AgentOverlayStyle::parse("FACE"),
            Some(AgentOverlayStyle::Face)
        );
    }

    /// An unknown style or corner (a center one too) and an unknown agent
    /// feedback level each warn once and use the default.
    #[test]
    fn config_validate_warns_unknown_agent_overlay_values_and_feedback() {
        let mut config = validatable_config("groq");
        let matching = |config: &Config, needle: &str| -> Vec<String> {
            config
                .validate()
                .unwrap()
                .into_iter()
                .map(|w| w.message)
                .filter(|m| m.contains(needle))
                .collect()
        };
        config.agent_overlay = Some(AgentOverlayConfig {
            enabled: None,
            style: "blob".to_string(),
            corner: "bottom-center".to_string(),
        });
        let style = matching(&config, "[agent_overlay] style");
        assert_eq!(style.len(), 1, "{style:?}");
        assert!(style[0].contains("\"blob\"") && style[0].contains("using \"orb\""));
        let corner = matching(&config, "[agent_overlay] corner");
        assert_eq!(corner.len(), 1, "{corner:?}");
        assert!(
            corner[0].contains("\"bottom-center\"") && corner[0].contains("using \"bottom-right\""),
            "{}",
            corner[0]
        );
        let overlay = config.agent_overlay.clone().unwrap();
        assert_eq!(overlay.style(), AgentOverlayStyle::Orb);
        assert_eq!(overlay.corner(), AgentOverlayCorner::BottomRight);
        for (style, corner) in [("orb", "bottom-right"), ("Face", "top-left")] {
            config.agent_overlay = Some(AgentOverlayConfig {
                enabled: Some(true),
                style: style.to_string(),
                corner: corner.to_string(),
            });
            assert!(matching(&config, "[agent_overlay]").is_empty());
        }

        let mut jarvis = agent_entry("jarvis", None);
        jarvis.feedback = "chatty".to_string();
        config.agents = vec![jarvis];
        let feedback = matching(&config, "unknown feedback value");
        assert_eq!(feedback.len(), 1, "{feedback:?}");
        assert!(feedback[0].contains("'chatty'") && feedback[0].contains("uses brief"));
        // The entry is kept: no "skipped" warning.
        assert!(matching(&config, "is skipped").is_empty());
    }

    #[test]
    fn only_an_active_sidecar_rejects_bad_extra_field_names() {
        let mut config: Config = toml::from_str(
            "[general]\nbackend = 'asr'\n[groq]\napi_key = 'k'\n\
             [asr-sidecar.extra_fields]\n'options.語 []' = 'raw value'\n",
        )
        .unwrap();
        config.validate().expect("a provider's own field");
        for name in [
            "",
            " ",
            " field",
            "field ",
            "bad\nname",
            "bad\0name",
            "bad\"name",
            "bad\\name",
            "file",
            "model",
            "language",
            "hotwords",
            "response_format",
            "timestamp_granularities",
            "timestamp_granularities[]",
        ] {
            config.asr_sidecar.as_mut().expect(name).extra_fields =
                BTreeMap::from([(name.into(), "value".into())]);
            let err = config.validate_to_write().expect_err(name).to_string();
            assert!(err.contains(&format!("{name:?}")), "{name:?}: {err}");
        }

        config.general.backend = "groq".into();
        config.validate().expect("unused sidecar");
        config.recording = Some(RecordingConfig {
            backend: Some("vibevoice".into()),
            ..Default::default()
        });
        assert_eq!(config.validate().is_err(), cfg!(feature = "recording"));
    }

    /// The OpenRouter warnings `validate` gives `toml`.
    fn openrouter_warnings(toml: &str) -> Vec<String> {
        let config: Config = toml::from_str(toml).unwrap();
        config
            .validate()
            .expect("config validates")
            .into_iter()
            .map(|w| w.message)
            .filter(|m| m.contains("OpenRouter"))
            .collect()
    }

    /// The asr-sidecar backend on OpenRouter, which ignores the prompt and
    /// the vocabulary: one warning naming what is set.
    #[test]
    fn openrouter_ignores_the_prompt_and_vocabulary() {
        let warnings = openrouter_warnings(
            r#"
            [general]
            backend = "asr-sidecar"
            prompt = "Arch Linux"
            vocabulary = ["PKGBUILD"]

            [asr-sidecar]
            url = "https://openrouter.ai/api/v1/audio/transcriptions"
            "#,
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("[general] prompt and vocabulary are ignored on OpenRouter"),
            "{warnings:?}"
        );
        assert!(!warnings[0].contains(['\u{2013}', '\u{2014}']));

        // The alias, with only a prompt; then only a term among blanks.
        let warnings = openrouter_warnings(
            r#"
            [general]
            backend = "asr"
            prompt = "Arch Linux"

            [asr-sidecar]
            url = "HTTPS://OpenRouter.ai/api/v1/audio/transcriptions"
            "#,
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("[general] prompt is ignored"));
        let warnings = openrouter_warnings(
            r#"
            [general]
            backend = "asr-sidecar"
            vocabulary = ["  ", "PKGBUILD"]

            [asr-sidecar]
            url = "https://openrouter.ai/api/v1/audio/transcriptions"
            "#,
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("[general] vocabulary is ignored"));
    }

    /// A sidecar elsewhere sends both, and with nothing set there is
    /// nothing to lose.
    #[test]
    fn openrouter_warning_needs_openrouter_and_a_hint() {
        let elsewhere = openrouter_warnings(
            r#"
            [general]
            backend = "asr-sidecar"
            prompt = "Arch Linux"
            vocabulary = ["PKGBUILD"]

            [asr-sidecar]
            url = "http://127.0.0.1:8765/transcribe"
            "#,
        );
        assert!(elsewhere.is_empty(), "{elsewhere:?}");
        let blank = openrouter_warnings(
            r#"
            [general]
            backend = "asr-sidecar"
            prompt = "   "
            vocabulary = ["", " "]

            [asr-sidecar]
            url = "https://openrouter.ai/api/v1/audio/transcriptions"
            "#,
        );
        assert!(blank.is_empty(), "{blank:?}");
        // An OpenRouter [asr-sidecar] url no backend uses.
        let unused = openrouter_warnings(
            r#"
            [general]
            backend = "groq"
            prompt = "Arch Linux"

            [groq]
            api_key = "k"

            [asr-sidecar]
            url = "https://openrouter.ai/api/v1/audio/transcriptions"
            "#,
        );
        assert!(unused.is_empty(), "{unused:?}");
    }

    /// Recordings on OpenRouter warn too, once with dictation there as well,
    /// naming only what the paths in use send: a recording sends the
    /// vocabulary and never `[general] prompt`, so a prompt alone is lost
    /// only to dictation there.
    #[cfg(feature = "recording")]
    #[test]
    fn openrouter_warning_covers_recordings() {
        let config = |general: &str, hints: &str| {
            format!(
                r#"
                [general]
                backend = "{general}"
                {hints}

                [groq]
                api_key = "k"

                [asr-sidecar]
                url = "https://openrouter.ai/api/v1/audio/transcriptions"

                [recording]
                backend = "asr-sidecar"
                "#
            )
        };
        let both = "prompt = \"Arch Linux\"\nvocabulary = [\"PKGBUILD\"]";
        for (general, hints, want) in [
            ("groq", both, Some("[general] vocabulary is ignored")),
            ("groq", "prompt = \"Arch Linux\"", None),
            (
                "asr-sidecar",
                both,
                Some("[general] prompt and vocabulary are"),
            ),
            (
                "asr-sidecar",
                "prompt = \"Arch Linux\"",
                Some("[general] prompt is"),
            ),
        ] {
            let warnings = openrouter_warnings(&config(general, hints));
            match want {
                Some(start) => {
                    assert_eq!(warnings.len(), 1, "{general}: {warnings:?}");
                    assert!(warnings[0].starts_with(start), "{general}: {warnings:?}");
                    // A date in the message would only age.
                    assert!(!warnings[0].contains("checked"), "{warnings:?}");
                }
                None => assert!(warnings.is_empty(), "{general}: {warnings:?}"),
            }
        }
    }

    /// The recording checks, in a build with the feature.
    #[cfg(feature = "recording")]
    mod recording {
        use super::*;

        fn recording_config(edit: impl FnOnce(&mut RecordingConfig)) -> Option<RecordingConfig> {
            let mut recording = RecordingConfig::default();
            edit(&mut recording);
            Some(recording)
        }

        fn recording_warnings(config: &Config) -> Vec<String> {
            config
                .validate()
                .expect("config validates")
                .into_iter()
                .map(|w| w.message)
                // The feature's own warnings, and a collision on its hotkey.
                .filter(|m| m.contains("[recording]") || m.contains("[hotkeys] recording"))
                .collect()
        }

        /// `diarization` defaults to `auto`, takes the four documented values
        /// as written, and refuses anything else when the file is read.
        #[test]
        fn recording_speaker_keys_parse() {
            let recording = RecordingConfig::default();
            assert_eq!(recording.diarization, DiarizationMode::Auto);
            assert!(!recording.shared_mic);
            for (value, want) in [
                ("auto", DiarizationMode::Auto),
                ("backend", DiarizationMode::Backend),
                ("sidecar", DiarizationMode::Sidecar),
                ("off", DiarizationMode::Off),
            ] {
                let config: Config = toml::from_str(&format!(
                    "[recording]\ndiarization = \"{value}\"\nshared_mic = true\n"
                ))
                .unwrap();
                let recording = RecordingConfig::effective(&config);
                assert_eq!(recording.diarization, want, "{value}");
                assert!(recording.shared_mic);
            }
            for bad in ["on", "Backend", ""] {
                let parsed: Result<Config, _> =
                    toml::from_str(&format!("[recording]\ndiarization = \"{bad}\"\n"));
                let err = parsed.expect_err(bad).to_string();
                assert!(err.contains("diarization"), "{bad}: {err}");
            }
            // Known keys: no unknown-key warning.
            assert!(unknown_config_keys(
                "[recording]\ndiarization = \"off\"\nshared_mic = true\nnum_speakers = 2\n\
             diarization_url = \"http://127.0.0.1:8770/diarize\"\n"
            )
            .is_empty());
            assert_eq!(recording.num_speakers, 0);
            assert_eq!(recording.diarization_url(), None);
            let blank = RecordingConfig {
                diarization_url: Some("  ".into()),
                ..Default::default()
            };
            assert_eq!(blank.diarization_url(), None, "blank is unset");
        }

        /// `name_speakers` is off by default and a known key; turned on
        /// without an `[llm]` section it warns, since the LLM can name nobody.
        #[test]
        fn name_speakers_needs_an_llm() {
            assert!(!RecordingConfig::default().name_speakers);
            let text = "[recording]\nname_speakers = true\n";
            let config: Config = toml::from_str(text).unwrap();
            assert!(RecordingConfig::effective(&config).name_speakers);
            assert!(unknown_config_keys(text).is_empty());

            let mut config = validatable_config("groq");
            config.recording = recording_config(|r| r.name_speakers = true);
            config.llm = None;
            let warnings = recording_warnings(&config);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("name_speakers = true but there is no [llm] section"),
                "{warnings:?}"
            );
            config.llm = Some(crate::llm::LlmConfig::default());
            assert!(recording_warnings(&config).is_empty());
            config.llm = None;
            config.recording = recording_config(|r| r.name_speakers = false);
            assert!(recording_warnings(&config).is_empty());
        }

        /// `summary` is off by default and a known key, as is
        /// `summary_instruction`; turned on without an `[llm]` section it warns.
        /// A blank instruction keeps the default rules.
        #[test]
        fn summary_needs_an_llm() {
            let recording = RecordingConfig::default();
            assert!(!recording.summary);
            assert_eq!(
                recording.summary_rules(),
                crate::recording::summary::DEFAULT_RULES
            );
            let text = "[recording]\nsummary = true\nsummary_instruction = \"  Five bullets.  \"\n";
            let config: Config = toml::from_str(text).unwrap();
            let effective = RecordingConfig::effective(&config);
            assert!(effective.summary);
            assert_eq!(effective.summary_rules(), "Five bullets.");
            assert!(unknown_config_keys(text).is_empty());
            let blank = RecordingConfig {
                summary_instruction: Some(" \n ".into()),
                ..Default::default()
            };
            assert_eq!(
                blank.summary_rules(),
                crate::recording::summary::DEFAULT_RULES
            );

            let mut config = validatable_config("groq");
            config.recording = recording_config(|r| r.summary = true);
            config.llm = None;
            let warnings = recording_warnings(&config);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("summary = true but there is no [llm] section"),
                "{warnings:?}"
            );
            config.llm = Some(crate::llm::LlmConfig::default());
            assert!(recording_warnings(&config).is_empty());
            config.llm = None;
            config.recording = recording_config(|r| r.summary = false);
            assert!(recording_warnings(&config).is_empty());
        }

        /// The sidecar's URL must be http(s), `sidecar` needs one, and the
        /// number of voices is 0 to 20: each a config error, since the user
        /// wrote it.
        #[test]
        fn diarization_sidecar_keys_are_validated() {
            let check = |edit: fn(&mut RecordingConfig)| {
                let mut config = validatable_config("groq");
                config.recording = recording_config(edit);
                config.validate().map(|_| ()).map_err(|e| e.to_string())
            };
            assert!(
                check(|r| r.diarization_url = Some("http://127.0.0.1:8770/diarize".into())).is_ok()
            );
            assert!(check(|r| {
                r.diarization = DiarizationMode::Sidecar;
                r.diarization_url = Some("https://diar.lan/diarize".into());
            })
            .is_ok());
            let err =
                check(|r| r.diarization_url = Some("ws://127.0.0.1:8770".into())).unwrap_err();
            assert!(err.contains("http:// or https://"), "{err}");
            let err =
                check(|r| r.diarization_url = Some("127.0.0.1:8770/diarize".into())).unwrap_err();
            assert!(err.contains("diarization_url"), "{err}");
            let err = check(|r| r.diarization = DiarizationMode::Sidecar).unwrap_err();
            assert!(err.contains("needs diarization_url"), "{err}");
            assert!(check(|r| r.num_speakers = 20).is_ok());
            let err = check(|r| r.num_speakers = 21).unwrap_err();
            assert!(err.contains("num_speakers = 21"), "{err}");
        }

        /// `diarization = "backend"` with a backend that labels no speakers
        /// warns: each track would stay one speaker. An `asr-sidecar` may label
        /// them, so it does not.
        #[test]
        fn backend_diarization_needs_a_backend_that_labels_speakers() {
            let mut config = validatable_config("groq");
            config.recording = recording_config(|r| r.diarization = DiarizationMode::Backend);
            let warnings = recording_warnings(&config);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("does not tell voices apart"),
                "{warnings:?}"
            );

            config.recording = recording_config(|r| {
                r.diarization = DiarizationMode::Backend;
                r.backend = Some("asr-sidecar".into());
            });
            config.asr_sidecar = Some(AsrSidecarConfig {
                url: "http://127.0.0.1:8765/transcribe".into(),
                model: default_asr_sidecar_model(),
                api_key: None,
                extra_fields: Default::default(),
            });
            assert!(recording_warnings(&config)
                .iter()
                .all(|w| !w.contains("voices apart")));

            // With Deepgram, only its Whisper models cannot, and the warning
            // says the model is why.
            let mut config = validatable_config("deepgram");
            config.recording = recording_config(|r| r.diarization = DiarizationMode::Backend);
            assert!(recording_warnings(&config).is_empty(), "nova-3");
            config.deepgram.as_mut().unwrap().model = "whisper-large".into();
            let warnings = recording_warnings(&config);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0]
                    .contains("model = \"whisper-large\" is one of Deepgram's Whisper models"),
                "{warnings:?}"
            );

            // `auto` and `off` never warn.
            for mode in [DiarizationMode::Auto, DiarizationMode::Off] {
                let mut config = validatable_config("groq");
                config.recording = recording_config(|r| r.diarization = mode);
                assert!(recording_warnings(&config).is_empty(), "{mode:?}");
            }
        }

        #[test]
        fn recording_checks_are_skipped_when_the_feature_is_unused() {
            // A realtime dictation user who never touched recordings gets no
            // recording warning on every start.
            let config = validatable_config("openai-realtime");
            assert!(recording_warnings(&config).is_empty());
        }

        #[test]
        fn recording_max_duration_out_of_range_is_an_error() {
            for minutes in [0, MAX_RECORDING_DURATION_MINUTES + 1] {
                let mut config = validatable_config("groq");
                config.recording = recording_config(|m| m.max_duration_minutes = minutes);
                let err = config.validate().expect_err("out-of-range duration");
                assert!(err.to_string().contains("max_duration_minutes"), "{err}");
            }
            for minutes in [1, MAX_RECORDING_DURATION_MINUTES] {
                let mut config = validatable_config("groq");
                config.recording = recording_config(|m| m.max_duration_minutes = minutes);
                config.validate().expect("in-range duration");
            }
        }

        /// `[general] language` -> `[recording] language` -> the track's own key,
        /// each a default for the next.
        #[test]
        fn recording_languages_default_in_a_chain() {
            let both = |recording: &RecordingConfig| {
                (
                    recording.language_for(TrackKind::Mic, "en"),
                    recording.language_for(TrackKind::System, "en"),
                )
            };
            let mut recording = RecordingConfig::default();
            assert_eq!(both(&recording), ("en".into(), "en".into()));
            recording.language = Some("de".into());
            assert_eq!(both(&recording), ("de".into(), "de".into()));
            recording.system_language = Some("auto".into());
            assert_eq!(both(&recording), ("de".into(), "auto".into()));
            recording.mic_language = Some("fr".into());
            assert_eq!(both(&recording), ("fr".into(), "auto".into()));
            // Normalized like `-l`; a blank key counts as unset.
            recording.mic_language = Some(" PT_br ".into());
            recording.language = Some("  ".into());
            recording.system_language = None;
            assert_eq!(both(&recording), ("pt-BR".into(), "en".into()));

            // Parsed from config.toml.
            let config: Config = toml::from_str(
                "[general]\nlanguage = \"en\"\n[recording]\nlanguage = \"de\"\n\
             system_language = \"auto\"\n",
            )
            .unwrap();
            let recording = RecordingConfig::effective(&config);
            assert_eq!(
                recording.language_for(TrackKind::Mic, &config.general.language),
                "de"
            );
            assert_eq!(
                recording.language_for(TrackKind::System, &config.general.language),
                "auto"
            );
        }

        #[test]
        fn invalid_recording_language_is_an_error() {
            type Key = fn(&mut RecordingConfig) -> &mut Option<String>;
            let keys: [(&str, Key); 3] = [
                ("language", |r| &mut r.language),
                ("mic_language", |r| &mut r.mic_language),
                ("system_language", |r| &mut r.system_language),
            ];
            for (key, field) in keys {
                for bad in ["english", "", "1"] {
                    let mut config = validatable_config("groq");
                    config.recording = recording_config(|r| *field(r) = Some(bad.to_string()));
                    let err = config.validate().expect_err("invalid language").to_string();
                    assert!(
                        err.contains(&format!("[recording] {key} = \"{bad}\"")),
                        "{key} = {bad:?}: {err}"
                    );
                }
                for good in ["de", "auto", "en-US", "multi"] {
                    let mut config = validatable_config("groq");
                    config.recording = recording_config(|r| *field(r) = Some(good.to_string()));
                    assert!(
                        recording_warnings(&config).is_empty(),
                        "{key} = {good:?}: {:?}",
                        recording_warnings(&config)
                    );
                }
            }
        }

        /// `[recording] backend` has to take a file: a realtime one is an
        /// error naming the ones that do, an unknown or stub one an error,
        /// and each batch one is accepted with no warning.
        #[test]
        fn a_recording_backend_must_take_a_file() {
            const BATCH: &str = "groq, openai, deepgram";
            let rows: [(&str, &str, Option<&[&str]>); 8] = [
                ("groq", "openai-realtime", Some(&["openai-realtime", BATCH])),
                (
                    "groq",
                    "openai-compatible-realtime",
                    Some(&["openai-compatible-realtime", BATCH]),
                ),
                ("groq", "nope", Some(&[])),
                ("groq", "local-vosk", Some(&[])),
                ("openai-realtime", "groq", None),
                ("openai-realtime", "openai", None),
                ("openai-realtime", "deepgram", None),
                ("openai-realtime", "deepgram-streaming", None),
            ];
            for (dictation, backend, error) in rows {
                let mut config = validatable_config(dictation);
                config.recording = recording_config(|m| m.backend = Some(backend.to_string()));
                let Some(needles) = error else {
                    let warnings = recording_warnings(&config);
                    assert!(warnings.is_empty(), "{backend}: {warnings:?}");
                    continue;
                };
                let msg = config
                    .validate()
                    .expect_err(&format!("{backend} must be rejected"))
                    .to_string();
                for needle in needles {
                    assert!(msg.contains(needle), "{backend}: {msg}");
                }
            }
        }

        #[test]
        fn inherited_realtime_backend_is_a_warning_not_an_error() {
            // Via the hotkey alone, no [recording] section.
            let mut config = validatable_config("openai-realtime");
            config.hotkeys = Some(HotkeyConfig {
                recording: Some("Super+Shift+M".to_string()),
                ..Default::default()
            });
            let warnings = recording_warnings(&config);
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("openai-realtime") && w.contains("[recording] backend")),
                "{warnings:?}"
            );

            // Via a [recording] section that leaves the backend unset.
            let mut config = validatable_config("openai-compatible-realtime");
            config.recording = recording_config(|_| {});
            assert!(!recording_warnings(&config).is_empty());
        }

        #[test]
        fn recording_backend_without_credentials_warns() {
            // (backend, [local-transcribe] model, [general] language, needle)
            for (backend, model, language, needle) in [
                ("asr-sidecar", None, "en", "[asr-sidecar] url"),
                (
                    "local-transcribe",
                    Some("/nonexistent/whisrs-test/own.gguf"),
                    "en",
                    "a local-transcribe model file",
                ),
                (
                    "local-transcribe",
                    None,
                    "tr",
                    "a [local-transcribe] model that takes [general] language",
                ),
                (
                    "local-transcribe",
                    Some("models/own.gguf"),
                    "en",
                    "model = \"models/own.gguf\" is neither a catalog model nor a full path",
                ),
            ] {
                let mut config = validatable_config("groq");
                config.general.language = language.to_string();
                config.local_transcribe = Some(LocalTranscribeConfig {
                    model: model.map(str::to_string),
                    ..Default::default()
                });
                config.recording = recording_config(|m| m.backend = Some(backend.to_string()));
                let warnings = recording_warnings(&config);
                assert!(
                    warnings.iter().any(|w| w.contains(needle)),
                    "{backend} on {model:?}, language {language}: {warnings:?}"
                );
            }
        }

        /// `[recording] system_device` warns when it is the mic itself, or a
        /// source that is not a monitor; the presets and a monitor do not.
        #[test]
        fn a_recording_system_device_is_a_monitor_other_than_the_mic() {
            for (mic, system, warning) in [
                (
                    "alsa_input.usb-mic",
                    "alsa_input.usb-mic",
                    Some("same source"),
                ),
                ("default", "alsa_input.webcam", Some(".monitor")),
                ("default", "default", None),
                ("default", "none", None),
                (
                    "default",
                    "alsa_output.pci-0000.analog-stereo.monitor",
                    None,
                ),
            ] {
                let mut config = validatable_config("groq");
                config.audio.device = mic.to_string();
                config.recording = recording_config(|m| m.system_device = Some(system.to_string()));
                let warnings = recording_warnings(&config);
                match warning {
                    Some(needle) => {
                        assert_eq!(warnings.len(), 1, "{system}: {warnings:?}");
                        assert!(warnings[0].contains(needle), "{system}: {warnings:?}");
                    }
                    None => assert!(warnings.is_empty(), "{system}: {warnings:?}"),
                }
            }
        }

        #[test]
        fn recording_hotkey_collision_is_reported() {
            let mut config = validatable_config("groq");
            config.hotkeys = Some(HotkeyConfig {
                toggle: Some("Super+Shift+M".to_string()),
                recording: Some("shift+super+m".to_string()),
                ..Default::default()
            });
            let warnings = config.validate().unwrap();
            assert!(
                warnings
                    .iter()
                    .any(|w| w.message.contains("[hotkeys] recording")),
                "{warnings:?}"
            );
        }
    }

    /// A build without the recording feature ignores `[recording]` and
    /// `[hotkeys] recording`, and says so once.
    #[cfg(not(feature = "recording"))]
    mod without_recording {
        use super::*;

        const IGNORED: &str = "this whisrs was built without the recording feature";

        fn ignored_warnings(config: &Config) -> Vec<String> {
            config
                .validate()
                .expect("config validates")
                .into_iter()
                .map(|w| w.message)
                .filter(|m| m.contains("recording"))
                .collect()
        }

        fn hotkey(recording: &str) -> Option<HotkeyConfig> {
            Some(HotkeyConfig {
                recording: Some(recording.to_string()),
                ..Default::default()
            })
        }

        #[test]
        fn no_section_and_a_default_one_say_nothing() {
            let mut config = validatable_config("groq");
            assert!(ignored_warnings(&config).is_empty());
            // An empty `[recording]` table is the defaults.
            config.recording = toml::from_str::<Config>("[recording]\n").unwrap().recording;
            assert_eq!(config.recording, Some(RecordingConfig::default()));
            assert!(ignored_warnings(&config).is_empty());
            // A blank binding is unset.
            config.hotkeys = hotkey("  ");
            assert!(ignored_warnings(&config).is_empty());
        }

        #[test]
        fn a_section_that_differs_from_the_default_is_ignored_with_a_warning() {
            let mut config = validatable_config("groq");
            config.recording = toml::from_str::<Config>("[recording]\nsummary = true\n")
                .unwrap()
                .recording;
            assert_eq!(
                ignored_warnings(&config),
                [format!("{IGNORED}, so [recording] is ignored")]
            );
            // A value the feature would refuse is not checked: it is unused.
            config.recording = Some(RecordingConfig {
                max_duration_minutes: 0,
                backend: Some("openai-realtime".to_string()),
                ..Default::default()
            });
            assert_eq!(
                ignored_warnings(&config),
                [format!("{IGNORED}, so [recording] is ignored")]
            );
        }

        #[test]
        fn a_recording_hotkey_is_ignored_with_a_warning() {
            let mut config = validatable_config("groq");
            config.hotkeys = hotkey("Super+Shift+M");
            assert_eq!(
                ignored_warnings(&config),
                [format!("{IGNORED}, so [hotkeys] recording is ignored")]
            );
        }

        #[test]
        fn both_get_one_warning() {
            let mut config = validatable_config("groq");
            config.hotkeys = hotkey("Super+Shift+M");
            config.recording = Some(RecordingConfig {
                user_name: Some("Ada".to_string()),
                ..Default::default()
            });
            let warnings = ignored_warnings(&config);
            assert_eq!(
                warnings,
                [format!(
                    "{IGNORED}, so [recording] and [hotkeys] recording are ignored"
                )]
            );
            assert!(!warnings[0].contains('\u{2014}'), "no em dash");
        }

        /// The binding is never registered here, so it collides with
        /// nothing: the only warning is the one that says it is ignored.
        #[test]
        fn an_ignored_recording_hotkey_collides_with_nothing() {
            let mut config = validatable_config("groq");
            config.hotkeys = Some(HotkeyConfig {
                toggle: Some("Super+Shift+M".to_string()),
                recording: Some("shift+super+m".to_string()),
                ..Default::default()
            });
            let warnings: Vec<String> = config
                .validate()
                .unwrap()
                .into_iter()
                .map(|w| w.message)
                .collect();
            assert!(
                warnings.iter().all(|w| !w.contains("duplicate hotkey")),
                "{warnings:?}"
            );
            assert_eq!(
                ignored_warnings(&config),
                [format!("{IGNORED}, so [hotkeys] recording is ignored")]
            );
        }
    }

    /// Distinct bindings, an entry's own `hotkey` and `set_hotkey`, and
    /// empty hotkeys (which never fire) collide with nothing.
    #[test]
    fn config_validate_no_collision_warning_without_a_shared_combo() {
        let mut own_set_hotkey = llm_command("german", "Super+Shift+U");
        own_set_hotkey.set_hotkey = Some("Super+Shift+Alt+U".to_string());
        for (what, hotkeys, llm_commands) in [
            (
                "distinct bindings",
                Some(HotkeyConfig {
                    toggle: Some("Super+Shift+D".to_string()),
                    cancel: Some("Super+Shift+Escape".to_string()),
                    command: Some("Super+Shift+C".to_string()),
                    speak: Some("Super+Shift+R".to_string()),
                    recording: Some("Super+Shift+M".to_string()),
                    next_profile: None,
                    hold: Some("Super+Shift+H".to_string()),
                }),
                vec![
                    llm_command("german", "Super+Shift+T"),
                    llm_command("summarize", "Super+Shift+S"),
                ],
            ),
            ("an entry's own set_hotkey", None, vec![own_set_hotkey]),
            (
                "empty hotkeys",
                None,
                vec![llm_command("german", ""), llm_command("summarize", "")],
            ),
        ] {
            let mut config = validatable_config("groq");
            config.hotkeys = hotkeys;
            config.llm_commands = llm_commands;
            let warnings = config.validate().unwrap();
            assert!(
                warnings
                    .iter()
                    .all(|w| !w.message.contains("duplicate hotkey binding")),
                "{what}: no collision warning expected: {warnings:?}"
            );
        }
    }

    #[test]
    fn config_validate_set_hotkey_equal_to_hotkey_not_double_reported() {
        // Textually equal set_hotkey already has a dedicated warning; the
        // generic collision pass must not report the same mistake twice.
        let mut config = validatable_config("groq");
        let mut entry = llm_command("german", "Super+Shift+T");
        entry.set_hotkey = Some("Super+Shift+T".to_string());
        config.llm_commands.push(entry);

        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("set_hotkey equal to hotkey")),
            "the dedicated warning must still fire: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .all(|w| !w.message.contains("duplicate hotkey binding")),
            "the generic collision warning would be redundant here: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_warns_llm_commands_with_streaming_backend() {
        for backend in [
            "deepgram-streaming",
            "openai-realtime",
            "openai-compatible-realtime",
        ] {
            let mut config = validatable_config(backend);
            config
                .llm_commands
                .push(llm_command("german", "Super+Shift+T"));

            let warnings = config.validate().unwrap();
            let warning = warnings
                .iter()
                .find(|w| w.message.contains("llm_commands run one-shot"))
                .unwrap_or_else(|| {
                    panic!(
                        "backend {backend} streams but llm_commands transcribe in one batch \
                         call; expected a warning, got: {warnings:?}"
                    )
                });
            assert!(
                warning
                    .message
                    .contains(&format!("backend = \"{backend}\"")),
                "the warning must name the backend: {}",
                warning.message
            );
            assert!(
                warning.message.contains("still work"),
                "the warning must say llm_commands degrade, not fail: {}",
                warning.message
            );
        }
    }

    // ── Toggle-path LLM post-processing ─────────────────────────────────

    #[test]
    fn config_validate_warns_llm_post_process_with_streaming_backend() {
        // local-whisper and local-transcribe are in this list even though
        // they are absent from the llm_commands one: their transcribe() is a
        // real batch path, but dictation with them streams (local-whisper by
        // default, with no [local-whisper] section here), so the flag no-ops
        // there too.
        for backend in [
            "deepgram-streaming",
            "openai-realtime",
            "openai-compatible-realtime",
            "local-whisper",
            "local-transcribe",
        ] {
            let mut config = validatable_config(backend);
            config.general.llm_post_process = true;

            let warnings = config.validate().unwrap();
            let warning = warnings
                .iter()
                .find(|w| {
                    w.message
                        .contains("[general] llm_post_process = true does not apply")
                })
                .unwrap_or_else(|| {
                    panic!("expected a post-processing warning for {backend}, got: {warnings:?}")
                });
            assert!(
                warning
                    .message
                    .contains(&format!("backend = \"{backend}\"")),
                "the warning must name the backend: {}",
                warning.message
            );
            assert!(
                warning.message.contains("skips the rewrite"),
                "the warning must say the flag does nothing, not that it degrades: {}",
                warning.message
            );
            assert!(
                warning.message.contains("asr-sidecar"),
                "the warning must name a backend the user can actually switch to: {}",
                warning.message
            );
            assert_no_stub_backend_advice(&warning.message);
        }
    }

    #[test]
    fn config_validate_no_llm_post_process_warning_for_batch_backend() {
        for backend in ["groq", "deepgram", "openai"] {
            let mut config = validatable_config(backend);
            config.general.llm_post_process = true;

            let warnings = config.validate().unwrap();
            assert!(
                warnings.iter().all(|w| !w
                    .message
                    .contains("[general] llm_post_process = true does not apply")),
                "backend {backend} goes through the batch path; no streaming warning expected: \
                 {warnings:?}"
            );
        }
    }

    #[test]
    fn config_validate_local_whisper_no_segmentation_takes_batch_path() {
        // segmentation = "none" makes local-whisper dictation non-streaming,
        // so post-processing is available.
        for segmentation in ["none", " None "] {
            let mut config = validatable_config("local-whisper");
            config.general.llm_post_process = true;
            config.input.paste = true;
            config.local_whisper = Some(LocalWhisperConfig {
                segmentation: segmentation.to_string(),
                ..LocalWhisperConfig::new("/m.bin".to_string())
            });

            let warnings = config.validate().unwrap();
            assert!(
                warnings
                    .iter()
                    .all(|w| !w.message.contains("does not apply")),
                "segmentation {segmentation:?} dictates through the batch path; no \
                 streaming warning expected: {warnings:?}"
            );
        }
    }

    // `is_unsegmented` re-implements `SegmentationMode::parse` because the
    // backend module is a stub without the feature. Tie the two together so
    // the config warnings never disagree with what the backend does.
    #[cfg(feature = "local-whisper")]
    #[test]
    fn local_whisper_is_unsegmented_matches_backend_parse() {
        use crate::transcription::local_whisper::SegmentationMode;

        for segmentation in [
            "none", " NONE ", "None", "silence", "window", "bogus", "", "nones",
        ] {
            let config = LocalWhisperConfig {
                segmentation: segmentation.to_string(),
                ..LocalWhisperConfig::new("/m.bin".to_string())
            };
            assert_eq!(
                config.is_unsegmented(),
                SegmentationMode::parse(segmentation) == SegmentationMode::Unsegmented,
                "segmentation {segmentation:?}"
            );
        }
    }

    #[test]
    fn config_validate_local_whisper_post_process_warning_points_at_no_segmentation() {
        for (backend, expect_hint) in [("local-whisper", true), ("openai-realtime", false)] {
            let mut config = validatable_config(backend);
            config.general.llm_post_process = true;
            config.input.paste = true;

            let warnings = config
                .validate()
                .unwrap_or_else(|e| panic!("{backend}: {e}"));
            let warning = warnings
                .iter()
                .find(|w| w.message.contains("llm_post_process = true does not apply"))
                .unwrap_or_else(|| panic!("{backend}: {warnings:?}"));
            assert_eq!(
                warning.message.contains("segmentation = \"none\""),
                expect_hint,
                "{backend}: {}",
                warning.message
            );
        }
    }

    #[test]
    fn config_validate_quiet_when_llm_post_process_is_off() {
        // The flag is what triggers the warning — a streaming backend on its
        // own must stay quiet about post-processing.
        let config = validatable_config("openai-realtime");
        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .all(|w| !w.message.contains("llm_post_process")),
            "post-processing is off; no warning expected: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_warns_llm_post_process_without_llm_section() {
        let mut config = validatable_config("groq");
        config.general.llm_post_process = true;
        config.llm = None;

        let warnings = config.validate().unwrap();
        assert!(
            warnings.iter().any(|w| w
                .message
                .contains("llm_post_process = true but no [llm] section")),
            "expected a missing-[llm] warning, got: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_warns_llm_post_process_with_empty_instruction() {
        let mut config = validatable_config("groq");
        config.general.llm_post_process = true;
        config.general.llm_instruction = "   ".to_string();

        let warnings = config.validate().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("llm_instruction is empty")),
            "expected an empty-instruction warning, got: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_no_streaming_warning_for_batch_backend_llm_commands() {
        // local-whisper and local-transcribe are deliberately absent from the
        // streaming list here because their transcribe() supports batch.
        for backend in ["groq", "local-whisper", "local-transcribe"] {
            let mut config = validatable_config(backend);
            config
                .llm_commands
                .push(llm_command("german", "Super+Shift+T"));

            let warnings = config.validate().unwrap();
            assert!(
                warnings
                    .iter()
                    .all(|w| !w.message.contains("llm_commands run one-shot")),
                "backend {backend} has a real batch path; no streaming warning expected: \
                 {warnings:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Inert [general] prompt / vocabulary
    // -----------------------------------------------------------------------

    /// The backends whose `sends_prompt` is false for a reason that matters:
    /// they transcribe for real, and the prompt is dropped on the way to the
    /// wire. `local-vosk`/`local-parakeet` also answer false but transcribe
    /// nothing, so they are deliberately absent. `local-transcribe` runs the
    /// default model for `[general] language` ("en"), Parakeet Unified.
    const PROMPTLESS_BACKENDS: [&str; 5] = [
        "deepgram",
        "deepgram-streaming",
        "openai-realtime",
        "openai-compatible-realtime",
        "local-transcribe",
    ];

    /// A config on `backend` with a prompt and a vocabulary that both have
    /// something to lose. `openai-realtime` is pinned to gpt-realtime-whisper,
    /// the model `whisrs setup` preselects and the promptless case.
    fn inert_prompt_config(backend: &str) -> Config {
        let mut config = validatable_config(backend);
        config.general.prompt = Some("Transcribe technical dictation.".to_string());
        config.general.vocabulary = vec![
            "whisrs".to_string(),
            "Hyprland".to_string(),
            "   ".to_string(),
        ];
        if backend == "openai-realtime" {
            config.openai.as_mut().unwrap().model = "gpt-realtime-whisper".to_string();
        }
        config
    }

    #[test]
    fn config_openai_realtime_model_falls_back_to_the_daemon_literal() {
        let mut config = validatable_config("openai-realtime");
        config.openai = None;
        assert_eq!(config.openai_realtime_model(), "gpt-realtime-whisper");
        assert_ne!(config.openai_realtime_model(), default_openai_model());
    }

    /// Every "[general] prompt is ignored" message has to end somewhere the
    /// user can actually go. Telling them a key they set does nothing and
    /// stopping there leaves them stuck.
    ///
    /// Asserted per shape rather than as "one of these words appears": the
    /// message shapes offer different escape hatches, and a check that
    /// accepts any of them passes on a message that has had its closing
    /// sentence deleted, because the diagnosis half still names a backend.
    fn assert_prompt_warning_offers_a_way_out(config: &Config, backend: &str, message: &str) {
        let required: &[&str] = match backend {
            "deepgram" | "deepgram-streaming" => match config.deepgram_hint_channel() {
                // The second channel is live, so it is the way out.
                DeepgramHintChannel::Live => &["[general] vocabulary", "keyterm query params"],
                // The model takes keyterm but every term is dropped by the
                // limits, and `deepgram_keyterm_warnings` has said "0 of N" in
                // the same breath. The channel is revived by trimming, not by
                // being pointed at as it stands.
                DeepgramHintChannel::NothingFits { .. } => &["Trim [general] vocabulary"],
                // The channel is dead on this model, and
                // `deepgram_keyterm_warnings` says so in the same breath. Only
                // the model switch revives it, so that has to be what this
                // names.
                DeepgramHintChannel::Unsupported => &["Switch [deepgram] model to a nova-3 model"],
            },
            // No hint channel at all: another model on the same backend, or
            // another backend entirely.
            "openai-realtime" => &["gpt-live-transcribe", "gpt-transcribe", "groq"],
            "openai-compatible-realtime" => &["groq"],
            // The vocabulary is a hint channel of its own on a model that
            // takes it; on one that does not, another backend.
            "local-transcribe" => match config.local_transcribe_model().and_then(|f| f.entry) {
                Some(entry) if entry.vocabulary => &["Use [general] vocabulary"],
                _ => &["groq"],
            },
            other => panic!(
                "backend {other} warns that [general] prompt is ignored, but this assertion does \
                 not know what it should offer instead. Add the shape here rather than letting a \
                 message with no way out through: {message}"
            ),
        };
        for needle in required {
            assert!(
                message.contains(needle),
                "the [general] prompt warning for backend {backend} must name a destination that \
                 actually works; expected {needle:?} in: {message}"
            );
        }
    }

    /// Pull the "[general] prompt is ignored" warning out of `validate()`,
    /// checking everything every shape of it must satisfy on the way.
    fn prompt_warning_through_validate(config: &Config, backend: &str) -> String {
        let warnings = config.validate().unwrap();
        let warning = warnings
            .iter()
            .find(|w| w.message.contains("[general] prompt is ignored"))
            .unwrap_or_else(|| {
                panic!(
                    "backend {backend} puts no prompt on the wire, so [general] prompt is \
                     discarded; expected a warning, got: {warnings:?}"
                )
            });
        assert!(
            warning
                .message
                .contains(&format!("backend = \"{backend}\"")),
            "the warning must name the backend: {}",
            warning.message
        );
        assert_inert_prompt_advice_is_reachable(&warning.message);
        assert_prompt_warning_offers_a_way_out(config, backend, &warning.message);
        warning.message.clone()
    }

    #[test]
    fn config_validate_warns_prompt_ignored_on_promptless_backends() {
        // Through validate(), not the helper, so the wiring is pinned too.
        for backend in PROMPTLESS_BACKENDS {
            let mut config = inert_prompt_config(backend);
            config.general.vocabulary.clear();

            prompt_warning_through_validate(&config, backend);
        }

        // The shape the loop above cannot reach: same backend string, a
        // `[deepgram] model` that takes no keyterm, and therefore a different
        // way out. `validatable_config` pins the default nova-3.
        for backend in ["deepgram", "deepgram-streaming"] {
            let mut config = inert_prompt_config(backend);
            config.general.vocabulary.clear();
            config.deepgram.as_mut().unwrap().model = "nova-2".to_string();

            prompt_warning_through_validate(&config, backend);
        }
    }

    #[test]
    fn config_inert_prompt_on_deepgram_without_keyterm_points_at_the_model_not_the_vocabulary() {
        // Both warnings fire here, back to back, and they have to agree.
        // `deepgram_keyterm_warnings` has just told the user the vocabulary is
        // dropped because keyterm is a Nova-3/Flux feature; a prompt warning
        // answering "use [general] vocabulary instead" would recommend, in the
        // very next line, the thing that was called dead in the previous one.
        for backend in ["deepgram", "deepgram-streaming"] {
            let mut config = inert_prompt_config(backend);
            config.deepgram.as_mut().unwrap().model = "nova-2".to_string();

            let warnings = config.validate().unwrap();
            let keyterm = warnings
                .iter()
                .find(|w| {
                    w.message
                        .contains("[general] vocabulary is ignored with [deepgram] model")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "nova-2 rejects keyterm, so the vocabulary really is dropped; this test \
                         needs both warnings present to show they agree, got: {warnings:?}"
                    )
                });
            assert!(
                keyterm.message.contains("nova-3"),
                "the keyterm warning's way out is the model switch: {}",
                keyterm.message
            );

            let prompt = prompt_warning_through_validate(&config, backend);
            assert!(
                !prompt.contains("[general] vocabulary"),
                "[general] vocabulary is dropped on this model — the warning above says so — so \
                 the prompt warning must not send the user to it: {prompt}"
            );
            assert!(
                prompt.contains("nova-3"),
                "the prompt warning must point at the switch that gives Deepgram a hint channel \
                 back: {prompt}"
            );
        }
    }

    /// One term nothing can make fit: past the query budget on its own, so
    /// `effective_keyterms` drops it whatever else is in the list. Sized off
    /// the constant rather than the 5000 characters the report used, so it
    /// cannot quietly start fitting if the budget is raised.
    fn unfittable_keyterm() -> String {
        "x".repeat(deepgram::KEYTERM_QUERY_BUDGET_BYTES + 1)
    }

    #[test]
    fn config_inert_prompt_on_deepgram_with_no_keyterm_room_points_at_trimming() {
        // The *other* way `deepgram_keyterm_warnings` reports the vocabulary
        // as dropped, and the one a split on `supports_keyterm` alone misses:
        // nova-3 does take keyterm, so the model test passes, but a term past
        // the query budget leaves `effective_keyterms` empty and zero terms go
        // on the wire. "Use [general] vocabulary instead ... it does bias
        // transcription" would then recommend a channel delivering nothing, in
        // the line right after the one saying 0 of 1 reach Deepgram — the same
        // contradiction the nova-2 arm was split out to stop.
        for backend in ["deepgram", "deepgram-streaming"] {
            let mut config = inert_prompt_config(backend);
            // `validatable_config` pins the default nova-3, so the keyterm
            // channel is supported here and only the terms are the problem.
            config.general.vocabulary = vec![unfittable_keyterm()];
            assert!(
                deepgram::supports_keyterm(&config.deepgram_model()),
                "this case is about a model that does take keyterm; a pre-Nova-3 one is the \
                 test above"
            );

            let warnings = config.validate().unwrap();
            let keyterm = warnings
                .iter()
                .find(|w| w.message.contains("usable term(s) reach"))
                .unwrap_or_else(|| {
                    panic!(
                        "one oversized term is dropped by the keyterm limits; this test needs \
                         both warnings present to show they agree, got: {warnings:?}"
                    )
                });
            assert!(
                keyterm.message.contains("0 of 1 usable term(s) reach"),
                "the vocabulary has to be delivering nothing for this case to exist: {}",
                keyterm.message
            );
            assert!(
                keyterm.message.contains("Trim the list"),
                "the keyterm warning's way out is the trim; the prompt warning has to point at \
                 the same one: {}",
                keyterm.message
            );

            let prompt = prompt_warning_through_validate(&config, backend);
            assert!(
                !prompt.contains("Use [general] vocabulary instead"),
                "[general] vocabulary carries zero terms on this config — the warning above \
                 says so — so the prompt warning must not recommend it as the channel that \
                 works: {prompt}"
            );
            assert!(
                !prompt.contains("does bias transcription"),
                "nothing reaches the model through either channel here; claiming the \
                 vocabulary biases transcription is the contradiction: {prompt}"
            );
            assert!(
                prompt.contains("Trim [general] vocabulary"),
                "trimming is what revives the channel, so that is where the warning has to \
                 point: {prompt}"
            );
        }
    }

    /// A vocabulary the keyterm limits drop *part* of: more terms than
    /// [`deepgram::KEYTERM_MAX_TERMS`] admits, each short enough that the term
    /// count is what bites rather than [`deepgram::KEYTERM_QUERY_BUDGET_BYTES`]
    /// or [`deepgram::KEYTERM_MAX_WORDS`].
    ///
    /// Sized off the cap rather than written out as a count, so it cannot rot
    /// into an all-fit list when a limit moves: asking for more terms than the
    /// term cap admits leaves at least one on the floor whatever the three
    /// numbers are, and a raised cap that hands the byte budget or the word
    /// cap the decision instead still drops some and keeps some. The caller
    /// asserts the split is real before relying on it, so if some future
    /// combination of limits does make this list fit whole, the test says so
    /// instead of quietly passing.
    fn partially_dropped_vocabulary() -> Vec<String> {
        (0..deepgram::KEYTERM_MAX_TERMS + 5)
            .map(|i| format!("term{i}"))
            .collect()
    }

    #[test]
    fn config_inert_prompt_on_deepgram_with_a_partial_keyterm_drop_points_at_the_vocabulary() {
        // The Live/NothingFits boundary, which nothing else in this file
        // stands on. `deepgram_hint_channel` asks whether `effective_keyterms`
        // is *empty*, not whether it is *short*, and that is the whole reason
        // the NothingFits arm can say "none of the N term(s) ... fit" — it is
        // only reached when none do. Widening the test to `effective < usable`
        // leaves every other test here green while making this config print
        // "none of the 205 term(s) in [general] vocabulary fit the keyterm
        // limits" directly beneath `deepgram_keyterm_warnings`' "200 of 205
        // usable term(s) reach Deepgram": the same contradiction the
        // three-state channel exists to prevent, with the numbers
        // swapped. The two warnings are built from one pair of functions
        // precisely so they cannot disagree about a number, and a partial drop
        // is the only shape where the wrong test disagrees.
        for backend in ["deepgram", "deepgram-streaming"] {
            let mut config = inert_prompt_config(backend);
            // `validatable_config` pins the default nova-3, so the model takes
            // keyterm and only the limits decide how much arrives.
            config.general.vocabulary = partially_dropped_vocabulary();
            assert!(
                deepgram::supports_keyterm(&config.deepgram_model()),
                "a partial drop needs a model that takes keyterm at all"
            );

            let usable = deepgram::usable_keyterms(&config.general.vocabulary).count();
            let effective = deepgram::effective_keyterms(&config.general.vocabulary).len();
            assert!(
                effective > 0 && effective < usable,
                "this fixture is a boundary case only while the limits drop *some* of it; \
                 {effective} of {usable} terms reach the wire"
            );

            let warnings = config.validate().unwrap();
            let keyterm = warnings
                .iter()
                .find(|w| w.message.contains("usable term(s) reach"))
                .unwrap_or_else(|| {
                    panic!(
                        "the keyterm limits drop part of this vocabulary; this test needs both \
                         warnings present to show they agree, got: {warnings:?}"
                    )
                });
            assert!(
                keyterm
                    .message
                    .contains(&format!("{effective} of {usable} usable term(s) reach")),
                "the keyterm warning has to report the partial delivery this case is about: {}",
                keyterm.message
            );

            assert!(
                matches!(config.deepgram_hint_channel(), DeepgramHintChannel::Live),
                "{effective} of {usable} term(s) are reaching Deepgram, so the keyterm channel \
                 is live and the prompt warning is allowed to point at it"
            );

            let prompt = prompt_warning_through_validate(&config, backend);
            assert!(
                prompt.contains("Use [general] vocabulary instead"),
                "part of the vocabulary does reach the model, so the channel that works is \
                 still the way out: {prompt}"
            );
            assert!(
                !prompt.contains("fit the keyterm limits"),
                "that clause is the NothingFits prose and it says none of the terms fit, while \
                 {effective} of {usable} do — printing it here contradicts the keyterm warning \
                 one line above: {prompt}"
            );
            assert!(
                !prompt.contains("Trim [general] vocabulary"),
                "trimming is the NothingFits way out; with a live channel the warning has to \
                 point at the channel instead: {prompt}"
            );
        }
    }

    /// Pull the "[general] vocabulary is ignored with backend" warning out of
    /// `validate()`, with the checks every shape of it must satisfy.
    fn vocabulary_warning_through_validate(config: &Config, backend: &str) -> String {
        let warnings = config.validate().unwrap();
        let warning = warnings
            .iter()
            .find(|w| {
                w.message
                    .contains("[general] vocabulary is ignored with backend")
            })
            .unwrap_or_else(|| {
                panic!(
                    "backend {backend} folds the vocabulary into a prompt it never sends; \
                     expected a warning, got: {warnings:?}"
                )
            });
        assert_inert_prompt_advice_is_reachable(&warning.message);
        warning.message.clone()
    }

    #[test]
    fn config_inert_prompt_lemonade_vocabulary_offers_deepgram_only_when_keyterm_would_land() {
        // "or to deepgram, which sends vocabulary as keyterm query params" is
        // advice about a config the user does not have yet, so it has to be
        // checked against the `[deepgram] model` they do have. Nothing else
        // will: `deepgram_keyterm_warnings` is gated on the *active* backend,
        // which is Lemonade here, so it stays silent about the stale section
        // this clause is about to send them to.
        let backend = "openai-compatible-realtime";

        let live = inert_prompt_config(backend);
        let message = vocabulary_warning_through_validate(&live, backend);
        assert!(
            message.contains("or to deepgram, which sends vocabulary as keyterm query params"),
            "the default nova-3 takes keyterm and the terms fit, so deepgram really is a way \
             out and the clause belongs: {message}"
        );

        // The scenario `deepgram_keyterm_warnings`' own doc comment calls
        // routine: `whisrs setup` wrote a `[deepgram]` section, the user
        // switched backends, and the model left behind predates keyterm.
        // Following the clause lands them on a config where the vocabulary is
        // dropped again, and this time nothing warns.
        let mut stale = inert_prompt_config(backend);
        stale.deepgram.as_mut().unwrap().model = "nova-2".to_string();
        let message = vocabulary_warning_through_validate(&stale, backend);
        assert!(
            !message.contains("deepgram"),
            "[deepgram] model = \"nova-2\" rejects keyterm, so deepgram is not a destination \
             for this vocabulary and must not be named: {message}"
        );
        assert!(
            message.contains("groq"),
            "dropping the deepgram clause must not leave the warning without a way out: \
             {message}"
        );

        // The other way the channel dies, the one Finding 1 is about: a model
        // that does take keyterm, and terms the limits drop whole.
        let mut unfittable = inert_prompt_config(backend);
        unfittable.general.vocabulary = vec![unfittable_keyterm()];
        let message = vocabulary_warning_through_validate(&unfittable, backend);
        assert!(
            !message.contains("deepgram"),
            "every term is dropped by the keyterm limits, so switching to deepgram would \
             deliver none of them: {message}"
        );
    }

    #[test]
    fn config_inert_prompt_never_warns_about_vocabulary_where_it_rides_its_own_channel() {
        // Deepgram and local-transcribe on Parakeet are promptless, so
        // warning A fires — but the vocabulary rides on its own (`keyterm`
        // query params, the engine run's terms) and really does bias
        // transcription, so warning B must not. Telling such a user their
        // vocabulary is ignored would push them off the one hint that works.
        for backend in ["deepgram", "deepgram-streaming", "local-transcribe"] {
            let config = inert_prompt_config(backend);
            let warnings = config.inert_prompt_warnings(backend);

            assert!(
                warnings
                    .iter()
                    .any(|w| w.message.contains("[general] prompt is ignored")),
                "backend {backend} has no prompt field; the prompt warning must still fire: \
                 {warnings:?}"
            );
            assert!(
                warnings.iter().all(|w| !w
                    .message
                    .contains("[general] vocabulary is ignored with backend")),
                "backend {backend} sends [general] vocabulary on its own — it is not ignored, \
                 and saying so would send the user away from the hint that works: {warnings:?}"
            );
        }
    }

    #[test]
    fn config_inert_prompt_warns_vocabulary_where_it_is_dropped_with_the_term_count() {
        // (backend, [local-transcribe] model, [general] language, what the
        // warning must say). A Cohere model takes no vocabulary: the way out
        // is a model for the language that does, else [replacements]. Unset,
        // the model is the language's default, and the message says so.
        for (backend, model, language, needle) in [
            ("openai-realtime", None, "en", "groq"),
            ("openai-compatible-realtime", None, "en", "groq"),
            (
                "local-transcribe",
                Some("cohere-2-nano"),
                "en",
                "Switch [local-transcribe] model to parakeet-unified-en or parakeet-v3, which \
                 take it",
            ),
            (
                "local-transcribe",
                Some("cohere-2"),
                "ja",
                "Use [replacements]",
            ),
            (
                "local-transcribe",
                None,
                "auto",
                "\"cohere-2-nano\" (the default for [general] language = \"auto\")",
            ),
        ] {
            let mut config = inert_prompt_config(backend);
            config.general.language = language.to_string();
            config.local_transcribe = Some(LocalTranscribeConfig {
                model: model.map(str::to_string),
                ..Default::default()
            });
            let warnings = config.inert_prompt_warnings(backend);
            let warning = warnings
                .iter()
                .find(|w| {
                    w.message
                        .contains("[general] vocabulary is ignored with backend")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "backend {backend} on {model:?} drops the vocabulary; expected a \
                         warning, got: {warnings:?}"
                    )
                });
            assert!(
                warning
                    .message
                    .contains(&format!("backend = \"{backend}\"")),
                "the warning must name the backend: {}",
                warning.message
            );
            // Two usable terms; the blank third one is not a term.
            assert!(
                warning.message.contains("2 term(s)"),
                "the warning must count only the non-blank terms: {}",
                warning.message
            );
            assert!(
                warning.message.contains(needle),
                "backend {backend} on {model:?}, language {language}: expected {needle:?} \
                 (the way out that works, or the model it is about) in: {}",
                warning.message
            );
            assert_inert_prompt_advice_is_reachable(&warning.message);
        }
    }

    #[test]
    fn config_inert_prompt_silent_for_blank_prompt_and_blank_vocabulary() {
        // Blank is absent. The prompt half is literally that — the daemon's
        // `transcription_prompt` trims and filters it away. The vocabulary
        // half is not: blank entries are joined into the runtime prompt like
        // any other. Either way there is nothing to report, because a
        // whitespace term biases nothing.
        for backend in PROMPTLESS_BACKENDS {
            let mut config = inert_prompt_config(backend);
            config.general.prompt = Some("   \t ".to_string());
            config.general.vocabulary = vec![String::new(), "  ".to_string()];

            let warnings = config.inert_prompt_warnings(backend);
            assert!(
                warnings.is_empty(),
                "backend {backend} has nothing to lose: a whitespace-only prompt never reaches \
                 the request at all, and a vocabulary of blanks carries no term to drop: \
                 {warnings:?}"
            );
        }
    }

    /// A validatable config on `backend` with `[openai] model` and
    /// `[openai] languages` set.
    fn openai_languages_config(backend: &str, model: &str, languages: &[&str]) -> Config {
        let mut config = validatable_config(backend);
        let openai = config.openai.as_mut().unwrap();
        openai.model = model.to_string();
        openai.languages = languages.iter().map(|code| code.to_string()).collect();
        config
    }

    /// The `[openai] languages` warnings out of `validate()`, which must
    /// never fail over that key: it never reaches the wire where it is inert.
    fn openai_languages_warnings_through_validate(config: &Config) -> Vec<String> {
        config
            .validate()
            .expect("[openai] languages warns, it never fails validation")
            .into_iter()
            .map(|w| w.message)
            .filter(|m| m.contains("[openai] languages"))
            .collect()
    }

    #[test]
    fn config_validate_silent_for_openai_languages_on_gpt_live_transcribe() {
        let config =
            openai_languages_config("openai-realtime", "gpt-live-transcribe", &["ru", "en"]);
        let warnings = openai_languages_warnings_through_validate(&config);
        assert!(
            warnings.is_empty(),
            "gpt-live-transcribe sends the list: {warnings:?}"
        );
    }

    #[test]
    fn config_validate_warns_openai_languages_ignored_elsewhere() {
        // groq is the case an arm-local check misses: a list left behind in
        // [openai] after switching backends.
        for (backend, model) in [
            ("openai-realtime", "gpt-4o-transcribe"),
            ("openai-realtime", "gpt-realtime-whisper"),
            ("openai", "gpt-live-transcribe"),
            ("groq", "gpt-live-transcribe"),
        ] {
            let config = openai_languages_config(backend, model, &["ru", "en"]);
            let warnings = openai_languages_warnings_through_validate(&config);
            assert!(
                warnings.len() == 1 && warnings[0].contains("is ignored"),
                "backend {backend} on model {model} never sends [openai] languages; expected \
                 one warning saying so, got: {warnings:?}"
            );
        }
    }

    #[test]
    fn config_validate_warns_blank_openai_language_codes() {
        let config =
            openai_languages_config("openai-realtime", "gpt-live-transcribe", &["ru", "", "  "]);
        let warnings = openai_languages_warnings_through_validate(&config);
        assert!(
            warnings.len() == 1 && warnings[0].contains("2 blank code(s)"),
            "blank codes are dropped before the wire, and the warning must count them: \
             {warnings:?}"
        );
    }

    /// The gate and `sends_prompt` both read `openai_model_supports_prompt`,
    /// so the totality test below cannot catch that function itself moving:
    /// both sides move with it and keep agreeing. This pins its absolute
    /// answers instead. The mixed-case row is the one that matters in
    /// practice, since the check is `eq_ignore_ascii_case` and a config is
    /// free to spell the model with capitals; making it case-sensitive leaves
    /// every other test green.
    #[test]
    fn openai_prompt_support_is_case_insensitive() {
        for (model, takes_prompt) in [
            ("gpt-realtime-whisper", false),
            ("GPT-Realtime-Whisper", false),
            ("gpt-live-transcribe", true),
            ("gpt-4o-transcribe", true),
        ] {
            assert_eq!(
                openai_model_supports_prompt(model),
                takes_prompt,
                "the prompt-support answer for {model} moved; the inert-prompt gate and \
                 openai-realtime's sends_prompt move silently with it"
            );
        }
    }

    /// One case for the test below: a backend name `validate()` routes, the
    /// model that name resolves to, and the real backend object that answers
    /// `sends_prompt` for it.
    struct SendsPromptCase {
        /// The `[general] backend` string, aliases included.
        name: &'static str,
        /// The model the daemon would put in the request for that name. Only
        /// the realtime and Deepgram arms read it, but it is carried for every
        /// case so the config and the request cannot describe different models.
        model: &'static str,
        backend: Box<dyn crate::transcription::TranscriptionBackend>,
    }

    /// The gate in `inert_prompt_warnings` is a hand-written list of backend
    /// name strings, and `TranscriptionBackend::sends_prompt` is the authority
    /// it exists to mirror. That method is *required* rather than defaulted
    /// precisely so a new backend cannot inherit a wrong answer — the same
    /// rule the `WindowTracker::get_focused_window_class` case study in
    /// CLAUDE.md is about. A string list one layer up quietly rebuilds the
    /// trap: a new promptless backend gets no warning, and nothing turns red.
    ///
    /// So ask the real impls. Instantiate every backend `Config::validate`
    /// can route to, hand each one a request carrying a prompt, and require
    /// the gate to produce the prompt warning exactly when `sends_prompt` is
    /// false.
    ///
    /// What makes that "every" rather than "the ones someone remembered": the
    /// case list is checked against `BACKEND_NAMES` at the end, and `validate`
    /// rejects any `[general] backend` outside that const before it reaches a
    /// match arm. So a new backend cannot be selectable without an entry in
    /// the const, and cannot have an entry in the const without a case here.
    /// [`BACKEND_NAMES`]' own doc records what the hand-written case list this
    /// replaced let through.
    ///
    /// Three limits, stated rather than implied. The daemon's `create_backend`
    /// lives in a separate binary crate and cannot be called from here, so
    /// what is proved is agreement for every name `validate` routes; a backend
    /// wired into the factory and nowhere else is not covered, but it is also
    /// not reachable, because `validate` rejects its name first. The two
    /// local-whisper names are skipped when the feature is off, where the real
    /// impl is not compiled in at all — the default-feature run covers them.
    /// And `local-transcribe` answers from the model it has loaded, so the
    /// case here is a catalog model, whose answer is known before it loads; a
    /// `.gguf` of the user's own is left out of the gate on purpose (see
    /// `inert_prompt_warnings`).
    #[test]
    fn config_inert_prompt_gate_agrees_with_every_sends_prompt_impl() {
        use crate::transcription::asr_sidecar::AsrSidecarBackend;
        use crate::transcription::deepgram::{DeepgramRestBackend, DeepgramStreamingBackend};
        use crate::transcription::groq::GroqBackend;
        use crate::transcription::openai_compatible_realtime::OpenAiCompatibleRealtimeBackend;
        use crate::transcription::openai_realtime::OpenAIRealtimeBackend;
        use crate::transcription::openai_rest::OpenAIRestBackend;
        use crate::transcription::TranscriptionConfig;

        // `local-vosk` and `local-parakeet` are deliberately absent. They
        // answer `sends_prompt() == false` like the four promptless backends,
        // but their `transcribe()` bails with "not yet implemented" — nothing
        // is discarded because nothing is transcribed, so a warning about a
        // dropped hint would be describing a request that never happens. They
        // are the one exception to the rule this test enforces, and it is
        // written down here rather than left to be rediscovered.
        let mut cases = vec![
            SendsPromptCase {
                name: "deepgram",
                model: "nova-3",
                backend: Box::new(DeepgramRestBackend::new(String::new(), Default::default())),
            },
            SendsPromptCase {
                name: "deepgram-streaming",
                model: "nova-3",
                backend: Box::new(DeepgramStreamingBackend::new(
                    String::new(),
                    Default::default(),
                )),
            },
            SendsPromptCase {
                name: "groq",
                model: "whisper-large-v3-turbo",
                backend: Box::new(GroqBackend::new(String::new())),
            },
            SendsPromptCase {
                name: "openai",
                model: "gpt-4o-mini-transcribe",
                backend: Box::new(OpenAIRestBackend::new(String::new())),
            },
            // Both sides of the per-model split, on one backend struct: the
            // promptless model `whisrs setup` preselects, a server-VAD one,
            // and gpt-live-transcribe, which is manual-commit and still takes
            // the prompt. The gate has to follow the model here, not the
            // backend name or the turn-detection mode.
            SendsPromptCase {
                name: "openai-realtime",
                model: "gpt-realtime-whisper",
                backend: Box::new(OpenAIRealtimeBackend::new(String::new())),
            },
            SendsPromptCase {
                name: "openai-realtime",
                model: "gpt-4o-transcribe",
                backend: Box::new(OpenAIRealtimeBackend::new(String::new())),
            },
            SendsPromptCase {
                name: "openai-realtime",
                model: "gpt-live-transcribe",
                backend: Box::new(OpenAIRealtimeBackend::new(String::new())),
            },
            // The check is `eq_ignore_ascii_case`, so a config that spells
            // the model with capitals is still promptless. The gate reads the
            // same function, so it has to agree here too.
            SendsPromptCase {
                name: "openai-realtime",
                model: "GPT-Realtime-Whisper",
                backend: Box::new(OpenAIRealtimeBackend::new(String::new())),
            },
            SendsPromptCase {
                name: "openai-compatible-realtime",
                model: "Whisper-Tiny",
                backend: Box::new(
                    OpenAiCompatibleRealtimeBackend::new(
                        "ws://localhost:1234/realtime".to_string(),
                        "Whisper-Tiny".to_string(),
                        "lemonade".to_string(),
                        "server-vad".to_string(),
                        None,
                    )
                    .expect("the same values validatable_config carries"),
                ),
            },
            // The model the config below resolves, built lazily: nothing
            // starts, so `sends_prompt` answers before any load, as at
            // config load.
            SendsPromptCase {
                name: "local-transcribe",
                model: "cohere-2-nano",
                backend: Box::new(
                    crate::transcription::local_transcribe::LocalTranscribeBackend::new(
                        LocalTranscribeConfig {
                            model: Some("cohere-2-nano".to_string()),
                            ..Default::default()
                        }
                        .model_file("en"),
                        Default::default(),
                        None,
                    ),
                ),
            },
        ];
        // The aliases are names `validate()` routes too, so the gate has to
        // answer for them as well — `asr`/`vibevoice` reach the sidecar and
        // `local` reaches whisper.cpp.
        for name in ["asr-sidecar", "asr", "vibevoice"] {
            cases.push(SendsPromptCase {
                name,
                model: "",
                backend: Box::new(AsrSidecarBackend::new(
                    "http://127.0.0.1:8765/transcribe".to_string(),
                    None,
                )),
            });
        }
        // Gated so the test still compiles under --no-default-features: the
        // stub that stands in for the real backend there answers `false`
        // (there is no request-building code to read the answer off), which
        // is the opposite of what whisper.cpp does.
        #[cfg(feature = "local-whisper")]
        for name in ["local-whisper", "local"] {
            cases.push(SendsPromptCase {
                name,
                model: "",
                backend: Box::new(
                    crate::transcription::local_whisper::LocalWhisperBackend::new(String::new()),
                ),
            });
        }

        // The half that makes this total. Every name a user can select is in
        // `BACKEND_NAMES` — `validate()` rejects the rest before the match —
        // so requiring a case per entry is requiring a case per backend.
        for entry in BACKEND_NAMES {
            if entry.kind == BackendNameKind::Stub {
                // The documented exception above: nothing is discarded because
                // nothing is transcribed.
                continue;
            }
            if !cfg!(feature = "local-whisper") && matches!(entry.name, "local-whisper" | "local") {
                // The real impl is not compiled in, so there is no answer to
                // agree with. The default-feature run is where these are
                // covered.
                continue;
            }
            assert!(
                cases.iter().any(|case| case.name == entry.name),
                "{} is a backend validate() routes, so a user can select it and hit the \
                 inert-prompt gate, but this test has no case for it. Add one — with the \
                 backend's real impl, not a guess at its sends_prompt answer.",
                entry.name
            );
        }

        for case in &cases {
            // Every name here must be one `validate()` actually routes, or
            // the agreement proved below is about a string nobody can set.
            if let Err(e) = validatable_config(case.name).validate() {
                let message = e.to_string();
                assert!(
                    !message.contains("Unknown backend"),
                    "{} is not a backend validate() can see: {message}",
                    case.name
                );
            }

            let mut config = inert_prompt_config(case.name);
            // One model, read by both sides: the gate resolves it from the
            // config, the impl reads it off the request.
            if !case.model.is_empty() {
                match case.name {
                    "deepgram" | "deepgram-streaming" => {
                        config.deepgram.as_mut().unwrap().model = case.model.to_string();
                    }
                    "openai" | "openai-realtime" => {
                        config.openai.as_mut().unwrap().model = case.model.to_string();
                    }
                    "local-transcribe" => {
                        config.local_transcribe = Some(LocalTranscribeConfig {
                            model: Some(case.model.to_string()),
                            ..Default::default()
                        });
                    }
                    _ => {}
                }
            }
            let request = TranscriptionConfig {
                language: "en".to_string(),
                model: case.model.to_string(),
                prompt: config.general.prompt.clone(),
                keyterms: Vec::new(),
                diarize: false,
                vad: Default::default(),
                soft_voices: true,
                upload: None,
            };
            assert!(
                request
                    .prompt
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty()),
                "the request must carry a prompt, or neither side has anything to answer about"
            );

            let warnings = config.inert_prompt_warnings(case.name);
            let warned = warnings
                .iter()
                .any(|w| w.message.contains("[general] prompt is ignored"));
            assert_eq!(
                warned,
                !case.backend.sends_prompt(&request),
                "backend {} on model {:?} answers sends_prompt() == {}; the [general] prompt \
                 warning must fire exactly when that is false, and the gate in \
                 inert_prompt_warnings says otherwise",
                case.name,
                case.model,
                case.backend.sends_prompt(&request)
            );
            // The vocabulary rides in the prompt, so a backend that sends the
            // prompt loses neither key.
            if case.backend.sends_prompt(&request) {
                assert!(
                    warnings.is_empty(),
                    "backend {} on model {:?} sends the prompt, so neither key is inert: \
                     {warnings:?}",
                    case.name,
                    case.model
                );
            }
        }
    }
}
