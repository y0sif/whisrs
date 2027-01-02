//! LLM integration for command mode and `[[llm_commands]]`.
//!
//! Sends selected text + a voice instruction to an LLM chat API and returns
//! the rewritten text. Supports any OpenAI-compatible `/chat/completions`
//! endpoint — OpenAI, Groq, or a local server (LM Studio, Ollama, llama.cpp
//! server, ...). Point `[llm] api_url` at the local server (e.g.
//! `http://localhost:1234/v1/chat/completions` for LM Studio) and set
//! `model` to whatever the server has loaded; a server on this machine
//! ([`is_local_url`]) needs no `api_key`, and the config TUI lists its
//! models ([`local_models_url`], [`fetch_model_list`]).
//!
//! [`chat`] is the plain entry point for any other use: a prepared
//! conversation in, the reply out minus any reasoning, with a time limit. The
//! recording feature names speakers with it.
//!
//! One rewrite entry point, [`rewrite_text`], shared by both callers: `whisrs command`
//! applies a spoken instruction to the text the user selected, and an
//! `[[llm_commands]]` entry does the same with the roles swapped (dictated
//! text + a preset instruction). A generic instruction — "treat the following
//! text as a request and output only what is asked" — turns an entry into
//! request-in / text-out generation.
//!
//! Whatever comes back is typed at the user's cursor, so this module also owns
//! the *text* side of making a reply safe to type: [`clean_llm_output`] strips
//! the wrappers models add, and [`contains_line_break`] answers the one
//! question the injection site needs in order to decide whether a reply may be
//! sent to a terminal. The decision itself is not here — see
//! `daemon/injection.rs`, which knows what is focused.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Configuration for the LLM backend used in command mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "LlmSettings")]
pub struct LlmConfig {
    /// API key for the LLM provider.
    pub api_key: String,
    /// Chat model to use (e.g. "gpt-6-luna", "llama-3.3-70b-versatile").
    pub model: String,
    /// API base URL. Defaults to OpenAI. Set to Groq or other provider URL.
    pub api_url: String,
    /// `reasoning_effort` of each chat request. `None` leaves it out, so the
    /// model uses its default.
    pub reasoning_effort: Option<String>,
}

// An explicit model always wins. Resolve an omitted one after reading the URL.
#[derive(Default, Deserialize)]
#[serde(default)]
struct LlmSettings {
    api_key: String,
    model: Option<String>,
    api_url: Option<String>,
    reasoning_effort: Option<String>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        LlmSettings::default().into()
    }
}

impl From<LlmSettings> for LlmConfig {
    fn from(settings: LlmSettings) -> Self {
        let api_url = settings
            .api_url
            .unwrap_or_else(|| "https://api.openai.com/v1/chat/completions".into());
        Self {
            api_key: settings.api_key,
            model: settings
                .model
                .unwrap_or_else(|| default_llm_model(&api_url).to_owned()),
            api_url,
            reasoning_effort: settings.reasoning_effort,
        }
    }
}

pub(crate) fn is_openai_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim()).is_ok_and(|u| u.host_str() == Some("api.openai.com"))
}

pub(crate) fn default_llm_model(api_url: &str) -> &'static str {
    if is_openai_url(api_url) {
        "gpt-6-luna"
    } else {
        // Other servers can still use this name, including as a local alias.
        "gpt-4o-mini"
    }
}

/// A named custom LLM command: dictate → the configured instruction is
/// applied to the transcribed text by the LLM → the result is typed at the
/// cursor. Unlike command mode (`[hotkeys] command`), this doesn't touch the
/// selection or clipboard — it's a toggle-recording flavor of plain
/// dictation, just with an LLM post-processing step and a fixed instruction
/// instead of a spoken one.
///
/// Each entry gets its own global hotkey, registered the same way as the
/// built-in `[hotkeys]` entries. Uses the shared `[llm]` config — there's no
/// per-command model/key override (keep the config surface small; add one
/// only if real usage shows it's needed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCommandConfig {
    /// Unique identifier — used in logs and by `whisrs llm-command <name>`
    /// for compositor keybind integration (same pattern as `whisrs toggle`).
    pub name: String,
    /// Key combo string (e.g. "Super+Shift+T"), same format as `[hotkeys]`.
    /// Runs the command: dictate → LLM applies `instruction` → type at cursor.
    pub hotkey: String,
    /// Optional second key combo that *reprograms* this command: press it with
    /// text selected and the highlighted text becomes the new `instruction`
    /// (saved to config, applied live). Same format as `hotkey`. Absent = the
    /// instruction can only be changed by editing the config.
    #[serde(default)]
    pub set_hotkey: Option<String>,
    /// Instruction applied to the dictated text (e.g. "Translate the following
    /// text into German. Return only the translated text."). Can be replaced at
    /// runtime via `set_hotkey`.
    pub instruction: String,
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

/// One message of a chat request ([`chat`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatMessage {
    role: String,
    content: String,
}

impl ChatMessage {
    pub fn system(content: &str) -> Self {
        Self {
            role: "system".to_string(),
            content: content.to_string(),
        }
    }

    pub fn user(content: String) -> Self {
        Self {
            role: "user".to_string(),
            content,
        }
    }

    fn assistant(content: &str) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.to_string(),
        }
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatResponseMessage,
    /// Why the model stopped: `stop`, or `length` for a reply cut off at
    /// its output limit. Not every server sends it.
    #[serde(default)]
    finish_reason: Option<String>,
}

/// A reply from [`chat_reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatReply {
    /// The reply as it arrived, minus any reasoning (`strip_reasoning`).
    pub content: String,
    /// Why the model stopped, when the server says: `length` means the
    /// reply was cut off at the model's output limit.
    pub finish_reason: Option<String>,
}

impl ChatReply {
    /// The model stopped at its output limit: the reply is cut off.
    pub fn is_cut_off(&self) -> bool {
        self.finish_reason.as_deref() == Some("length")
    }
}

#[derive(Deserialize)]
struct ChatResponseMessage {
    /// `null` from a server that put the whole reply in a separate
    /// reasoning field: an empty reply.
    #[serde(default)]
    content: Option<String>,
}

/// The markers a thinking model puts around its reasoning: `<think>`, and the
/// thought channel of Gemma 4 and its post-trains (Nemotron 3.5 Bolt).
const REASONING_MARKERS: [(&str, &str); 2] =
    [("<think>", "</think>"), ("<|channel>", "<channel|>")];

/// The reply in `response`: its first choice's content, minus any reasoning.
/// A marker pair that a message of the request `sent` carries is left in:
/// there it is the user's text (code that handles it, say), not reasoning.
fn reply_from(response: ChatResponse, sent: &[ChatMessage]) -> ChatReply {
    let Some(choice) = response.choices.into_iter().next() else {
        return ChatReply {
            content: String::new(),
            finish_reason: None,
        };
    };
    let mut content = choice.message.content.unwrap_or_default();
    for (open, close) in REASONING_MARKERS {
        let quoted = sent
            .iter()
            .any(|m| m.content.contains(open) || m.content.contains(close));
        if !quoted {
            content = strip_reasoning(&content, open, close);
        }
    }
    ChatReply {
        content,
        finish_reason: choice.finish_reason,
    }
}

/// `text` without the reasoning a thinking model puts between `open` and
/// `close` before its answer, which is never meant to be typed, stored or
/// parsed. Every complete block goes; a `close` without its `open` (a chat
/// template that opens the block in the prompt) ends the reasoning, so only
/// the text after the last one is the answer; and an unclosed `open` (a model
/// cut off while thinking) drops everything from it to the end. A reply
/// without either marker comes back as it arrived.
fn strip_reasoning(text: &str, open: &str, close: &str) -> String {
    if !text.contains(open) && !text.contains(close) {
        return text.to_string();
    }
    let mut answer = text.to_string();
    while let Some(start) = answer.find(open) {
        let Some(len) = answer[start..].find(close) else {
            break;
        };
        answer.replace_range(start..start + len + close.len(), "");
    }
    if let Some(end) = answer.rfind(close) {
        answer.drain(..end + close.len());
    }
    if let Some(start) = answer.find(open) {
        answer.truncate(start);
    }
    answer.trim().to_string()
}

/// System prompt shared by command mode and every `[[llm_commands]]` entry.
///
/// Whatever comes back is typed at the cursor, so a preamble ("Sure! Here's
/// the command:"), a code fence, or wrapping quotes are not cosmetic — they
/// are corrupt output. Saying so in prose is necessary but demonstrably not
/// sufficient: this wording already forbade explanations, and gpt-4o-mini
/// still answered "To install Steam on Arch Linux, you can use the following
/// command: sudo pacman -S steam". [`REWRITE_EXAMPLES`] is the part that
/// actually moves the model; the prose is kept short so it does not compete
/// with the demonstrations.
const REWRITE_SYSTEM_PROMPT: &str = "You are a text editing assistant. The user will give you some selected text and an instruction. \
        Apply the instruction to the text and return ONLY the resulting text. \
        Your reply is typed straight into whatever the user has focused, so it must contain the artifact and nothing else: \
        no preamble, no explanation, no commentary, no surrounding quotes, no markdown formatting and no code fences.";

/// One demonstration turn, in the same frame a real turn uses.
struct RewriteExample {
    /// Plays the role of the selection (command mode) or the dictated text
    /// (`[[llm_commands]]`).
    selected_text: &'static str,
    instruction: &'static str,
    /// The whole assistant reply. Bare artifact, no preamble.
    reply: &'static str,
}

/// Few-shot turns prepended to every request.
///
/// The maintainer's report is the first one verbatim: asking for the Arch
/// command to install Steam came back as a sentence with the command buried in
/// it. Prose in the system prompt did not fix that, so the model is shown the
/// shape instead of told it.
///
/// Chosen to span what a turn can produce, because a single shell-command
/// example teaches "answer tersely" rather than "answer with only the
/// artifact":
///
/// 1. a shell command — one line, no sentence around it;
/// 2. a translation — the rewrite case, no "Translation:" label;
/// 3. an email — **multi-line on purpose**, so terseness is not overgeneralized
///    into "always answer in one line". Multi-line replies are legitimate and
///    are injected normally everywhere except a terminal (see
///    `daemon/injection.rs`).
/// 4. a spelling fix on question-shaped input — the counterweight to 1 and 3.
///
/// The instruction on examples 1 and 3 is the generic "treat the following
/// text as a request" wording from the documented generate recipe, so the
/// examples double as the demonstration for that configuration. Left at that,
/// two thirds of the set would demonstrate *request-fulfilment*, and a tuned
/// `[[llm_commands]]` entry — "Fix the spelling. Return only the corrected
/// text." — fed question-shaped dictation could have its question answered
/// instead of its text corrected. Example 4 is the same question, under a
/// transformation instruction, answered by transforming it: the instruction,
/// not the shape of the text, decides which job is done. It is deliberately
/// last, so it is the demonstration nearest the real request.
const REWRITE_EXAMPLES: &[RewriteExample] = &[
    RewriteExample {
        selected_text: "what is the command to install steam on arch linux",
        instruction: "Treat the following text as a request and output only what is asked.",
        reply: "sudo pacman -S steam",
    },
    RewriteExample {
        selected_text: "Where is the train station?",
        instruction: "Translate the following text into German. Return only the translation.",
        reply: "Wo ist der Bahnhof?",
    },
    RewriteExample {
        selected_text: "write my landlord an email about the leaking kitchen tap and ask for a plumber this week",
        instruction: "Treat the following text as a request and output only what is asked.",
        reply: "Hi Sam,\n\nThe kitchen tap has started leaking and it is getting worse through the day. Could you arrange for a plumber to come round this week?\n\nThanks,\nAlex",
    },
    RewriteExample {
        selected_text: "wht is teh comand to instal steam",
        instruction: "Fix the spelling and grammar. Return only the corrected text.",
        reply: "What is the command to install steam",
    },
];

/// Frame a (text, instruction) pair as one user turn. Used for the real turn
/// *and* for every example, so a demonstration is always shaped exactly like
/// the request it is demonstrating.
fn rewrite_user_message(selected_text: &str, instruction: &str) -> String {
    format!("Selected text:\n{selected_text}\n\nInstruction: {instruction}")
}

/// The full messages array for a rewrite: system prompt, the [`REWRITE_EXAMPLES`]
/// as alternating user/assistant turns, then the real request last.
fn rewrite_messages(selected_text: &str, instruction: &str) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(2 + REWRITE_EXAMPLES.len() * 2);
    messages.push(ChatMessage::system(REWRITE_SYSTEM_PROMPT));
    for example in REWRITE_EXAMPLES {
        messages.push(ChatMessage::user(rewrite_user_message(
            example.selected_text,
            example.instruction,
        )));
        messages.push(ChatMessage::assistant(example.reply));
    }
    messages.push(ChatMessage::user(rewrite_user_message(
        selected_text,
        instruction,
    )));
    messages
}

/// Characters that would end a line if they were injected. `\r` and `\n` are
/// the ones models actually emit; the rest are here because the injector's
/// two paths fail differently and neither fails safely — an unmapped
/// character falls through to a clipboard paste (plain Ctrl+V, which a
/// terminal reads as readline's quoted-insert and which silently splices
/// adjacent lines), while a mapped one is tapped as a real key.
///
/// `\r` is normalized away by [`clean_llm_output`] before this is consulted;
/// it is listed for the property test that pins the set.
const LINE_BREAKS: [char; 7] = [
    '\n',       // line feed
    '\r',       // carriage return — Return in the XKB keymap, i.e. a real Enter
    '\u{000b}', // vertical tab
    '\u{000c}', // form feed
    '\u{0085}', // next line
    '\u{2028}', // line separator
    '\u{2029}', // paragraph separator
];

/// Post-process an LLM reply before it is injected at the cursor. Applied to
/// **every** reply — command mode and `[[llm_commands]]` alike.
///
/// The prompt and the few-shot examples both tell the model not to fence or
/// pad its answer; this is the belt to those suspenders, because the failure
/// is expensive. A ```` ```bash ```` line is typed as if it were part of the
/// command, and a trailing newline at a shell prompt submits a command the
/// user has not read yet.
///
/// Line endings are normalized to `\n` first, so a CRLF reply cannot smuggle a
/// `\r` past [`contains_line_break`] (the keymap maps `\r` to Return, so a
/// surviving one is tapped as a real Enter mid-injection). Then a code fence
/// wrapping the *entire* answer is stripped — always, with no opt-out — and
/// the result is trimmed. A reply containing *several* fenced blocks is prose
/// about code, not a wrapper, and is left exactly as it came.
///
/// "Always" has a cost worth naming: an `[[llm_commands]]` entry whose
/// instruction genuinely asks for a fenced block ("wrap this in a python code
/// fence") cannot produce one — the fence is removed on the way to the cursor.
/// No config key buys it back. That is deliberate: the entries people actually
/// write want the artifact, a stray fence is typed as literal characters into
/// whatever is focused, and one config key per rare case is a worse trade than
/// documenting the limitation (see `docs/configuration.md`).
///
/// Cleaning only. Whether the result may be injected *here, now* depends on
/// what is focused, which this module cannot see: see
/// `daemon/injection.rs::prepare_llm_injection`.
pub fn clean_llm_output(text: &str) -> String {
    let normalized = normalize_line_endings(text);
    strip_wrapping_code_fence(&normalized).trim().to_string()
}

/// Whether `text` still holds a character that would end a line if injected.
///
/// The one fact the injection site needs from this module: at a shell prompt a
/// line break is an Enter that runs a command the user has not read, so a
/// multi-line reply aimed at a terminal is refused rather than typed. Nothing
/// is wrong with a multi-line reply as such — a translated paragraph or a
/// drafted email is exactly what an `[[llm_commands]]` entry is for — so the
/// refusal is the injection site's call, conditional on the target, not this
/// function's.
///
/// Expects [`clean_llm_output`] to have run first, which is what makes `\r`
/// and `\r\n` collapse to the `\n` case.
pub fn contains_line_break(text: &str) -> bool {
    text.contains(LINE_BREAKS)
}

/// Whether `c` is one of the characters [`contains_line_break`] looks for.
pub fn is_line_break(c: char) -> bool {
    LINE_BREAKS.contains(&c)
}

/// Normalize CRLF and bare CR to LF, so exactly one character has to be
/// looked for downstream.
fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Whether a fence's info string is a language tag (`bash`, `python`, `c++`,
/// ``) rather than content.
///
/// A tag is one token: no whitespace. `` ```bash echo hi `` is not a tag —
/// the model put part of its answer on the fence line, and stripping the
/// fence would delete `echo hi` silently. Such a block is left fenced, which
/// leaves a line break in it, which a terminal target then refuses to inject
/// (see `daemon/injection.rs`): the user is told rather than handed a
/// truncated command.
fn is_fence_language_tag(info: &str) -> bool {
    let info = info.trim();
    info.is_empty()
        || info
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '+' | '-' | '_' | '#' | '.'))
}

/// Strip a code fence that wraps the whole answer, returning `text` unchanged
/// when the answer isn't a single fenced block.
pub(crate) fn strip_wrapping_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return text;
    };
    // The opening fence's info string ("bash", "python", "") runs to the
    // first newline.
    let Some((info, body)) = rest.split_once('\n') else {
        return text;
    };
    if info.contains("```") {
        return text;
    }
    if !is_fence_language_tag(info) {
        // Content on the fence line: stripping would drop it. Leave the reply
        // whole and let the caller decide (see `is_fence_language_tag`).
        warn!(
            "llm: fenced reply carries content on the fence line; \
             leaving the fence in place rather than dropping it"
        );
        debug!("fence line: {:?}", info.trim());
        return text;
    }
    let Some(body) = body.trim_end().strip_suffix("```") else {
        return text;
    };
    if body.contains("```") {
        // More than one fenced block: not a single wrapper.
        return text;
    }
    body
}

/// How long `whisrs command` and an `[[llm_commands]]` entry wait for the
/// rewrite. The daemon stays in Transcribing until it comes back, and
/// `whisrs cancel` cannot leave that state, so a hung or still-thinking server
/// must not hold it forever. Dictation post-processing sets a shorter limit.
const REWRITE_TIMEOUT: Duration = Duration::from_secs(120);

/// Send text and an instruction to the LLM, returning the raw reply.
///
/// Shared by `whisrs command` (selection + spoken instruction) and every
/// `[[llm_commands]]` entry (dictated text + preset instruction). The reply is
/// returned as [`chat`] returns it; the caller runs it through
/// [`clean_llm_output`] and the injection gate before anything is typed. Gives
/// up after `REWRITE_TIMEOUT`.
pub async fn rewrite_text(
    config: &LlmConfig,
    selected_text: &str,
    instruction: &str,
) -> anyhow::Result<String> {
    debug!("instruction: {:?}", instruction);
    debug!("selected text: {:?}", selected_text);
    chat(
        config,
        rewrite_messages(selected_text, instruction),
        REWRITE_TIMEOUT,
    )
    .await
}

/// Send `messages` to the configured `/chat/completions` endpoint and return
/// the reply as it arrived, minus any reasoning: unlike command mode's, it is
/// not run through [`clean_llm_output`], so a caller that wants JSON or
/// Markdown gets it whole. Gives up after `timeout`.
pub async fn chat(
    config: &LlmConfig,
    messages: Vec<ChatMessage>,
    timeout: Duration,
) -> anyhow::Result<String> {
    chat_reply(config, messages, timeout)
        .await
        .map(|reply| reply.content)
}

/// [`chat`], with why the model stopped ([`ChatReply::finish_reason`]).
pub async fn chat_reply(
    config: &LlmConfig,
    messages: Vec<ChatMessage>,
    timeout: Duration,
) -> anyhow::Result<ChatReply> {
    let api_key = resolve_api_key(config, |var| std::env::var(var).ok())?;
    info!("llm: sending a chat request (model={})", config.model);
    let request = chat_with_key(config, api_key.bearer(), messages);
    match tokio::time::timeout(timeout, request).await {
        Ok(reply) => reply,
        Err(_) => anyhow::bail!("the LLM did not answer within {timeout:?}"),
    }
}

/// The credential for an LLM request and where it came from.
pub enum ApiKey<'a> {
    Config(&'a str),
    /// The provider's variable name and its value.
    Env(&'static str, String),
    /// A local server with no configured key gets no Authorization header.
    Local,
}

impl ApiKey<'_> {
    fn bearer(&self) -> Option<&str> {
        match self {
            Self::Config(key) => Some(key),
            Self::Env(_, key) => Some(key),
            Self::Local => None,
        }
    }
}

fn provider_key_var(api_url: &str) -> Option<&'static str> {
    let url = reqwest::Url::parse(api_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    match url.host_str()? {
        "api.openai.com" => Some("WHISRS_OPENAI_API_KEY"),
        "api.groq.com" => Some("WHISRS_GROQ_API_KEY"),
        _ => None,
    }
}

/// Prefer `[llm] api_key`. Only the provider's own HTTPS origin can use its
/// environment key. Setup and the key test follow the same rule as chat.
pub fn resolve_api_key(
    config: &LlmConfig,
    env: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<ApiKey<'_>> {
    if !config.api_key.is_empty() {
        return Ok(ApiKey::Config(&config.api_key));
    }
    let hint = if let Some(var) = provider_key_var(&config.api_url) {
        if let Some(key) = env(var).filter(|key| !key.is_empty()) {
            return Ok(ApiKey::Env(var, key));
        }
        format!(" or set {var}")
    } else if is_local_url(&config.api_url) {
        return Ok(ApiKey::Local);
    } else {
        String::new()
    };
    anyhow::bail!(
        "No LLM API key configured.\n\
         Add [llm] api_key to config.toml{hint}.\n\
         Run 'whisrs setup' to configure."
    )
}

/// Whether `url` is a server on this machine (localhost, 127.0.0.1 or ::1),
/// which needs no key.
pub fn is_local_url(url: &str) -> bool {
    local_server(url).is_some()
}

/// The llama.cpp preset, including alternate loopback names.
pub(crate) fn is_llama_cpp_url(url: &str) -> bool {
    let url = url.trim();
    let url = url.strip_suffix('/').unwrap_or(url);
    local_server(url).is_some_and(|server| {
        server.ends_with(":8080")
            && url
                .strip_suffix("/v1/chat/completions")
                .is_some_and(|base| base.eq_ignore_ascii_case(&format!("http://{server}")))
    })
}

/// The `host:port` of `url` when it is a server on this machine
/// ([`is_local_url`]).
fn local_server(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1") {
        return None;
    }
    Some(match url.port_or_known_default() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The model list of the server on this machine ([`is_local_url`]) that
/// `api_url` points at: the same base with `/models` for
/// `/chat/completions`, where llama.cpp's server, Ollama and LM Studio
/// serve it. `None` for any other URL, whose models are the catalog's.
pub fn local_models_url(api_url: &str) -> Option<String> {
    let api_url = api_url.trim();
    let base = api_url.strip_suffix("/chat/completions")?;
    is_local_url(api_url).then(|| format!("{base}/models"))
}

/// The model ids of an OpenAI-style model list, `{"data": [{"id": ...}]}`.
fn parse_model_list(body: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct ModelList {
        data: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
    }
    let list: ModelList = serde_json::from_str(body).ok()?;
    Some(list.data.into_iter().map(|model| model.id).collect())
}

/// The models the server at `models_url` ([`local_models_url`]) reports,
/// asked once within `timeout`; `None` when it is down or answers no list.
/// Blocking: for a thread of its own, never inside a tokio runtime.
pub fn fetch_model_list(models_url: &str, timeout: Duration) -> Option<Vec<String>> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("whisrs")
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .ok()?;
    let response = client.get(models_url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    parse_model_list(&response.text().ok()?)
}

/// How much of an error answer's body an error carries.
const ERROR_BODY_CHARS: usize = 300;

/// The `(api_url, model)` pairs that refused a temperature, so that later
/// requests to them leave it out.
static NO_TEMPERATURE: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

/// Whether an HTTP 400 body refuses `temperature`, as OpenAI's reasoning
/// models do for any value but the default.
fn is_temperature_refusal(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|value| value["error"]["param"] == "temperature")
}

/// POST a prepared messages array to the configured `/chat/completions`
/// endpoint. An endpoint that refuses the temperature gets the request again
/// without it.
///
/// `temperature` stays at 0.3: the preamble problem was a formatting habit,
/// not sampling noise, and it is addressed by the few-shot turns. Lowering it
/// further would also flatten the rewrite path's actual job (rephrasing,
/// translating, drafting), which is not what needed fixing.
async fn chat_with_key(
    config: &LlmConfig,
    api_key: Option<&str>,
    messages: Vec<ChatMessage>,
) -> anyhow::Result<ChatReply> {
    let endpoint = (config.api_url.clone(), config.model.clone());
    let refused = NO_TEMPERATURE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&endpoint);
    let mut request = ChatRequest {
        model: config.model.clone(),
        messages,
        temperature: (!refused).then_some(0.3),
        reasoning_effort: config.reasoning_effort.clone(),
    };

    let client = reqwest::Client::new();
    let response = loop {
        let response = post_chat(&client, config, api_key, &request).await?;
        let status = response.status();
        if status.is_success() {
            break response;
        }
        let body = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::BAD_REQUEST
            && request.temperature.is_some()
            && is_temperature_refusal(&body)
        {
            warn!(
                "llm: model {} refuses the temperature; using its default",
                config.model
            );
            NO_TEMPERATURE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(endpoint.clone());
            request.temperature = None;
            continue;
        }
        return Err(status_error(status, &body));
    };

    let reply = reply_from(
        response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("failed to parse LLM response")?,
        &request.messages,
    );

    info!("llm: LLM returned {} chars", reply.content.len());
    Ok(reply)
}

async fn post_chat(
    client: &reqwest::Client,
    config: &LlmConfig,
    api_key: Option<&str>,
    request: &ChatRequest,
) -> anyhow::Result<reqwest::Response> {
    let mut post = client.post(&config.api_url);
    if let Some(key) = api_key {
        post = post.header("Authorization", format!("Bearer {key}"));
    }
    post.header("Content-Type", "application/json")
        .json(request)
        .send()
        .await
        // Without the URL, which some endpoints carry a key in: the error
        // reaches recording.json when the LLM names speakers.
        .map_err(reqwest::Error::without_url)
        .with_context(|| match local_server(&config.api_url) {
            Some(server) => format!("could not reach the LLM server at {server}; is it running?"),
            None => "failed to reach the LLM API; check your internet connection".to_string(),
        })
}

fn status_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let message = if status.as_u16() == 401 {
        "LLM API: invalid API key; check [llm] api_key in config.toml".to_string()
    } else {
        let detail: String = body.trim().chars().take(ERROR_BODY_CHARS).collect();
        format!("LLM API error ({status}): {detail}")
    };
    crate::transcription::HttpStatusError {
        status: status.as_u16(),
        message,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(url: String) -> LlmConfig {
        LlmConfig {
            api_key: "local-key".into(),
            model: "local-model".into(),
            api_url: url,
            reasoning_effort: None,
        }
    }

    #[test]
    fn only_provider_origins_can_use_environment_keys() {
        const OPENAI: &str = "WHISRS_OPENAI_API_KEY";
        const GROQ: &str = "WHISRS_GROQ_API_KEY";
        for (url, expected) in [
            ("https://API.OPENAI.COM:443/v1", Some(OPENAI)),
            ("https://api.groq.com", Some(GROQ)),
            ("http://api.openai.com", None),
            ("https://api.groq.com:8443", None),
            (concat!("https://user@", "api.openai.com"), None),
            (concat!("https://:secret@", "api.groq.com"), None),
            ("https://api.openai.com.example.org", None),
            ("https://proxy.example.org/api.groq.com", None),
            ("https://generativelanguage.googleapis.com", None),
            ("invalid", None),
        ] {
            let config = LlmConfig {
                api_url: url.into(),
                ..LlmConfig::default()
            };
            let source = match resolve_api_key(&config, |_| Some("provider-key".into())) {
                Ok(ApiKey::Env(var, _)) => Some(var),
                Err(_) => None,
                _ => panic!("{url} accepted without an environment key"),
            };
            assert_eq!(source, expected, "{url}");
            let Err(error) = resolve_api_key(&config, |_| None) else {
                panic!("{url} accepted a missing key");
            };
            let hint = error.to_string();
            assert!(hint.contains("[llm] api_key"), "{url}: {hint}");
            for var in [OPENAI, GROQ] {
                assert_eq!(hint.contains(var), expected == Some(var), "{url}: {hint}");
            }
        }
    }

    /// A chat request posts the messages as given and returns the reply
    /// untouched: a fenced answer keeps its fence for the caller to read. A set
    /// `reasoning_effort` goes with them. A local server gets a bearer token
    /// only when the user gives it a key in the config.
    #[tokio::test]
    async fn chat_returns_the_reply_as_it_arrived() {
        use crate::transcription::test_server::serve_responses;
        const REPLY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"```json\n{\"S1\": null}\n```"}}]}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(serve_responses(listener, vec![(200, REPLY), (200, REPLY)]));
        let configured = LlmConfig {
            reasoning_effort: Some("low".into()),
            ..local(url)
        };
        let keyless = LlmConfig {
            api_key: String::new(),
            ..configured.clone()
        };
        let rows = [
            ("a configured key", configured, Some("Bearer local-key")),
            ("a local server with no key", keyless, None),
        ];
        for (name, config, _) in &rows {
            let key = resolve_api_key(config, |var| match var {
                "WHISRS_OPENAI_API_KEY" => Some("openai-key".into()),
                "WHISRS_GROQ_API_KEY" => Some("groq-key".into()),
                _ => None,
            })
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let messages = vec![
                ChatMessage::system("sys"),
                ChatMessage::user("hello".into()),
            ];
            let reply = chat_with_key(config, key.bearer(), messages)
                .await
                .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(reply.content, "```json\n{\"S1\": null}\n```", "{name}");
        }
        for ((name, _, auth), request) in rows.iter().zip(server.await.unwrap()) {
            assert_eq!(request.header("authorization"), *auth, "{name}");
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["model"], "local-model", "{name}");
            assert_eq!(body["messages"][0]["role"], "system", "{name}");
            assert_eq!(body["messages"][1]["content"], "hello", "{name}");
            assert_eq!(body["reasoning_effort"], "low", "{name}");
        }
    }

    /// What a caller gets of a reply: the answer, never a thinking model's
    /// reasoning in either marker style. A reply that is all reasoning, or
    /// `null`, is empty, which every caller already refuses. Markers the
    /// request itself carries come back as text.
    #[test]
    fn a_reply_carries_the_answer_without_its_reasoning() {
        use serde_json::json;
        const ASK: &str = "install steam";
        const CODE: &str = "/// Drops <think> and <|channel> blocks.\nfn strip() {}";
        for (name, sent, content, want) in [
            (
                "a lone close tag",
                ASK,
                json!("The user wants the Arch command.\n</think>\n\nsudo pacman -S steam"),
                "sudo pacman -S steam",
            ),
            (
                "a complete block",
                ASK,
                json!(
                    "<think>\nThe user wants the Arch command.\n</think>\n\nsudo pacman -S steam"
                ),
                "sudo pacman -S steam",
            ),
            (
                "several close tags",
                ASK,
                json!("first</think>second</think>sudo pacman -S steam"),
                "sudo pacman -S steam",
            ),
            (
                "an unclosed block after the answer",
                ASK,
                json!("sudo pacman -S steam\n<think>Was that"),
                "sudo pacman -S steam",
            ),
            (
                "cut off while thinking",
                ASK,
                json!("<think>The user wants"),
                "",
            ),
            (
                "a channel block",
                ASK,
                json!("<|channel>thought\nThe user wants it.\n<channel|>sudo pacman -S steam"),
                "sudo pacman -S steam",
            ),
            (
                "a lone channel close",
                ASK,
                json!("thought\nThe user wants it.\n<channel|>sudo pacman -S steam"),
                "sudo pacman -S steam",
            ),
            (
                "an unclosed channel",
                ASK,
                json!("<|channel>thought\nThe user"),
                "",
            ),
            ("markers the request carries", CODE, json!(CODE), CODE),
            ("null content", ASK, json!(null), ""),
        ] {
            let response: ChatResponse = serde_json::from_value(json!({
                "choices": [{"message": {"role": "assistant", "content": content}}]
            }))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            let sent = [ChatMessage::user(sent.into())];
            assert_eq!(reply_from(response, &sent).content, want, "{name}");
        }
    }

    /// An answer that is not a chat completion, an error answer, and a server
    /// on this machine that is not running leave the URL out; an answer
    /// carries at most 300 characters of the body.
    #[tokio::test]
    async fn chat_errors_are_short_and_leave_the_url_out() {
        use crate::transcription::test_server::serve_responses;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions?key=s3cret",
            listener.local_addr().unwrap()
        );
        let long: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
        let server = tokio::spawn(serve_responses(
            listener,
            vec![(200, "<html>not json</html>"), (500, long), (401, "{}")],
        ));
        let config = local(url);
        let send = || chat(&config, Vec::new(), Duration::from_secs(10));
        let err = format!("{:#}", send().await.unwrap_err());
        assert!(err.starts_with("failed to parse LLM response"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
        let err = send().await.unwrap_err();
        assert_eq!(crate::transcription::http_status(&err), Some(500));
        let err = format!("{err:#}");
        assert!(err.starts_with("LLM API error (500"), "{err}");
        assert_eq!(err.matches('x').count(), 300, "{err}");
        let err = send().await.unwrap_err();
        assert_eq!(crate::transcription::http_status(&err), Some(401));
        assert_eq!(
            format!("{err:#}"),
            "LLM API: invalid API key; check [llm] api_key in config.toml"
        );
        server.await.unwrap();
        let (_closed, addr) = crate::transcription::test_server::refused_addr();
        let unreachable = local(format!("http://{addr}/v1/chat/completions?key=s3cret"));
        let err = chat(&unreachable, Vec::new(), Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("could not reach the LLM server at {addr}; is it running?")
        );
        assert!(!format!("{err:#}").contains("s3cret"), "{err:#}");
    }

    /// Any other 400 is an error, sent once. An unset `reasoning_effort`
    /// stays off the wire.
    #[tokio::test]
    async fn a_refused_temperature_is_dropped_for_that_endpoint() {
        use crate::transcription::test_server::serve_responses;
        const REFUSAL: &str = r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.3 with this model.","type":"invalid_request_error","param":"temperature","code":"unsupported_value"}}"#;
        const OTHER: &str =
            r#"{"error":{"message":"Unknown model.","param":"model","code":"model_not_found"}}"#;
        const OK: &str = r#"{"choices":[{"message":{"role":"assistant","content":"done"}}]}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(serve_responses(
            listener,
            vec![(400, REFUSAL), (200, OK), (200, OK), (400, OTHER)],
        ));
        let refusing = local(url.clone());
        let other = LlmConfig {
            model: "other-model".into(),
            ..local(url)
        };
        let send = |config| chat(config, Vec::new(), Duration::from_secs(10));
        assert_eq!(send(&refusing).await.unwrap(), "done");
        assert_eq!(send(&refusing).await.unwrap(), "done");
        let err = send(&other).await.unwrap_err();
        assert_eq!(crate::transcription::http_status(&err), Some(400));
        let bodies: Vec<serde_json::Value> = server
            .await
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert!(bodies
            .iter()
            .all(|body| body.get("reasoning_effort").is_none()));
        let temperatures: Vec<Option<serde_json::Value>> = bodies
            .iter()
            .map(|body| body.get("temperature").cloned())
            .collect();
        let sent = Some(serde_json::json!(0.3));
        assert_eq!(temperatures, [sent.clone(), None, None, sent]);
    }

    /// A server that never answers ends in a clear error at the timeout.
    #[tokio::test]
    async fn chat_gives_up_at_the_timeout() {
        use crate::transcription::test_server::accept_request;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (stream, _) = accept_request(&listener).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(stream);
        });
        let started = std::time::Instant::now();
        let err = chat(&local(url), Vec::new(), Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(err.to_string(), "the LLM did not answer within 300ms");
        server.abort();
    }

    /// The framing every turn shares. Both callers depend on it: command mode
    /// puts the selection in `Selected text:` and `[[llm_commands]]` puts the
    /// dictated text there.
    #[test]
    fn a_turn_frames_the_text_and_the_instruction() {
        assert_eq!(
            rewrite_user_message("hello world", "make it shout"),
            "Selected text:\nhello world\n\nInstruction: make it shout"
        );
    }

    /// System prompt, then the examples as alternating user/assistant turns,
    /// then the real request last. Order is the whole mechanism: an example
    /// after the request would be read as a continuation of it.
    #[test]
    fn the_messages_array_is_system_then_examples_then_the_request() {
        let messages = rewrite_messages("hello world", "make it shout");

        assert_eq!(messages.len(), 2 + REWRITE_EXAMPLES.len() * 2);
        assert_eq!(messages[0], ChatMessage::system(REWRITE_SYSTEM_PROMPT));

        for (i, example) in REWRITE_EXAMPLES.iter().enumerate() {
            let user = &messages[1 + i * 2];
            let assistant = &messages[2 + i * 2];
            assert_eq!(
                user,
                &ChatMessage::user(rewrite_user_message(
                    example.selected_text,
                    example.instruction
                )),
                "example {i} must be framed exactly like a real request"
            );
            assert_eq!(assistant, &ChatMessage::assistant(example.reply));
        }

        let last = messages.last().expect("the request is the last turn");
        assert_eq!(
            last,
            &ChatMessage::user(rewrite_user_message("hello world", "make it shout"))
        );
    }

    /// The whole point of the examples: every demonstrated reply is the bare
    /// artifact. A preamble, a label, wrapping quotes or a code fence in one
    /// of these would teach the exact defect they exist to stop —
    /// gpt-4o-mini answering "To install Steam on Arch Linux, you can use the
    /// following command: sudo pacman -S steam".
    #[test]
    fn every_example_reply_is_the_bare_artifact() {
        for example in REWRITE_EXAMPLES {
            let reply = example.reply;
            assert_eq!(reply.trim(), reply, "{reply:?} is padded");
            assert!(!reply.contains("```"), "{reply:?} contains a code fence");
            assert!(
                !reply.starts_with('"') && !reply.starts_with('\''),
                "{reply:?} is quoted"
            );
            for preamble in [
                "Here is",
                "Here's",
                "Sure",
                "Certainly",
                "you can use",
                "The translation",
                "Translation:",
                "Command:",
            ] {
                assert!(
                    !reply.contains(preamble),
                    "{reply:?} demonstrates a preamble ({preamble:?})"
                );
            }
            // An example must survive its own cleaning unchanged, or it is
            // demonstrating something the cleaner would have to undo.
            assert_eq!(clean_llm_output(reply), reply, "{reply:?} is not clean");
        }
    }

    /// The shapes a turn can take. A shell command alone teaches "answer
    /// tersely"; the translation pins the rewrite case; the email keeps a
    /// legitimate multi-line answer in the demonstration set so terseness is
    /// not overgeneralized into "always one line"; and the spelling fix keeps
    /// request-fulfilment from taking over the set (see below).
    #[test]
    fn the_examples_cover_a_command_a_translation_an_email_and_a_transformation() {
        let replies: Vec<&str> = REWRITE_EXAMPLES.iter().map(|e| e.reply).collect();
        assert!(
            replies.contains(&"sudo pacman -S steam"),
            "the reported failure must be demonstrated verbatim: {replies:?}"
        );
        assert!(
            replies.contains(&"Wo ist der Bahnhof?"),
            "a translation example is missing: {replies:?}"
        );
        assert!(
            replies.iter().any(|r| contains_line_break(r)),
            "no example demonstrates a legitimate multi-line reply: {replies:?}"
        );
    }

    /// The instruction decides the job, not the shape of the text. Most of the
    /// set is generic "treat this as a request" fulfilment, so at least one
    /// example must show question-shaped input under a *transformation*
    /// instruction being transformed rather than answered — otherwise a tuned
    /// `[[llm_commands]]` entry ("Fix the spelling. Return only the corrected
    /// text.") fed a dictated question can get the question answered.
    #[test]
    fn an_example_transforms_question_shaped_input_instead_of_answering_it() {
        let example = REWRITE_EXAMPLES
            .iter()
            .find(|e| e.selected_text == "wht is teh comand to instal steam")
            .expect("the question-shaped transformation example is missing");

        assert_eq!(
            example.instruction, "Fix the spelling and grammar. Return only the corrected text.",
            "the instruction must be a transformation, not a request-fulfilment one"
        );
        assert_eq!(
            example.reply, "What is the command to install steam",
            "the reply must be the corrected text, not an answer to the question"
        );
        // The give-away that the question was answered instead of corrected:
        // the answer to it is example 1's reply, which must not appear here.
        assert!(
            !example.reply.contains("pacman"),
            "{:?} answers the question instead of transforming it",
            example.reply
        );
    }

    /// The prose half still has to forbid the wrappers outright — the examples
    /// show the shape, the prompt names the rule.
    #[test]
    fn the_system_prompt_forbids_wrappers() {
        for forbidden in [
            "no preamble",
            "no explanation",
            "no commentary",
            "no surrounding quotes",
            "no markdown formatting and no code fences",
        ] {
            assert!(
                REWRITE_SYSTEM_PROMPT.contains(forbidden),
                "the system prompt must forbid {forbidden:?}"
            );
        }
    }

    /// A fence wrapping the whole reply is stripped even when the body spans
    /// several lines: a fenced reply is never what the user wants typed, and
    /// where the body may then be injected is the injection site's call.
    /// Internal newlines and indentation survive — only the wrapper goes.
    #[test]
    fn clean_llm_output_strips_the_fence_from_a_multi_line_block() {
        assert_eq!(
            clean_llm_output("```python\ndef f():\n    return 1\n```"),
            "def f():\n    return 1"
        );
    }

    /// A reply that is not one fence around all of it is left as it came.
    /// Two fenced blocks are prose about code, not a wrapper: stripping the
    /// outer pair would splice unrelated text together. Inline backticks are
    /// content, not a fence. A fenced command followed by prose is no wrapper
    /// either, so the whole reply (command, fence, explanation) stays
    /// multi-line.
    #[test]
    fn a_reply_that_is_not_one_wrapper_is_left_as_it_came() {
        for (name, reply) in [
            (
                "two fenced blocks",
                "```sh\nfirst\n```\nthen run\n```sh\nsecond\n```",
            ),
            ("inline backticks", "run `pacman -S steam` as root"),
            (
                "a fence, then prose",
                "```\nrm -rf ~/data\n```\nThis deletes your data.",
            ),
        ] {
            assert_eq!(clean_llm_output(reply), reply, "{name}");
        }
    }

    /// A language tag is one token, so these fences are wrappers and the tag
    /// carries no content worth keeping.
    #[test]
    fn a_language_tag_fence_is_still_stripped() {
        for fence in ["```", "```bash", "```c++", "```python3", "```objective-c"] {
            assert_eq!(
                clean_llm_output(&format!("{fence}\nsudo pacman -S steam\n```")),
                "sudo pacman -S steam",
                "{fence:?} is a language tag, not content"
            );
        }
    }

    /// Content on the fence line is part of the answer, and a naive stripper
    /// deletes it silently: `"```bash echo hi\nrm -rf /tmp/x\n```"` would come
    /// back as `"rm -rf /tmp/x"`, a different command from the one the model
    /// wrote. The fence is left in place instead, which keeps the reply
    /// multi-line — and a multi-line reply aimed at a terminal is refused out
    /// loud rather than truncated.
    #[test]
    fn a_fence_info_line_with_content_is_never_dropped() {
        let cleaned = clean_llm_output("```bash echo hi\nrm -rf /tmp/x\n```");
        assert!(
            cleaned.contains("echo hi"),
            "content on the fence line must survive cleaning, got {cleaned:?}"
        );
        assert!(contains_line_break(&cleaned));
    }

    /// An unterminated fence: nothing to strip, so the ```` ```bash ```` line
    /// stays and a line break with it. Injecting this into a terminal types a
    /// stray Enter after `sudo` — running a half-typed privileged command.
    #[test]
    fn an_unterminated_fence_stays_multi_line() {
        let cleaned = clean_llm_output("```bash\nsudo rm -rf ~/data");
        assert_eq!(cleaned, "```bash\nsudo rm -rf ~/data");
        assert!(contains_line_break(&cleaned));
    }

    /// CRLF is normalized before anything else looks at the text. `\r` is in
    /// the XKB keymap (Return), so a surviving one is tapped as a real Enter
    /// mid-injection. A bare CR (old-Mac line ending, and what a model emits
    /// when it botches a CRLF) is a line break too, and is the exact
    /// character the keymap turns into Enter.
    #[test]
    fn crlf_is_normalized_away() {
        assert_eq!(
            clean_llm_output("sudo pacman -S steam\r\n"),
            "sudo pacman -S steam",
            "a trailing CRLF is just padding on a single-line answer"
        );

        for reply in ["echo one\r\necho two", "echo one\recho two"] {
            let cleaned = clean_llm_output(reply);
            assert_eq!(cleaned, "echo one\necho two", "{reply:?}");
            assert!(
                !cleaned.contains('\r'),
                "{reply:?}: no CR may survive cleaning"
            );
            assert!(contains_line_break(&cleaned), "{reply:?}");
        }
    }

    /// Every character the gate treats as a line break is detected, including
    /// the ones the keymap has no entry for — those fall through to a
    /// clipboard paste, whose plain Ctrl+V a terminal reads as readline's
    /// quoted-insert, silently splicing the lines together.
    #[test]
    fn every_line_break_character_is_detected() {
        for break_char in LINE_BREAKS {
            let cleaned = clean_llm_output(&format!("echo one{break_char}echo two"));
            assert!(
                contains_line_break(&cleaned),
                "U+{:04X} must be seen as a line break",
                break_char as u32
            );
        }
    }

    /// A single-line reply has no line break, however it arrived. A trailing
    /// newline typed at a shell prompt submits the command before the user
    /// has read it.
    #[test]
    fn a_single_line_reply_has_no_line_break() {
        for reply in [
            "sudo pacman -S steam",
            "```bash\nsudo pacman -S steam\n```",
            "```\nsudo pacman -S steam\n```\n",
            "  sudo pacman -S steam  \n",
            "\nsudo pacman -S steam\n",
        ] {
            let cleaned = clean_llm_output(reply);
            assert_eq!(cleaned, "sudo pacman -S steam", "{reply:?}");
            assert!(!contains_line_break(&cleaned), "{reply:?}");
        }
    }

    /// A `/v1/models` answer yields its model ids, in order, as llama.cpp's
    /// server, Ollama and LM Studio send it.
    #[test]
    fn a_model_list_answer_yields_its_ids() {
        for (name, body, want) in [
            (
                "llama.cpp's server",
                r#"{"models":[{"name":"cleanup-1","model":"cleanup-1"}],"object":"list","data":[{"id":"cleanup-1","aliases":["cleanup-1"],"tags":[],"object":"model","created":1797397739,"owned_by":"llamacpp","meta":{"n_params":596049920}}]}"#,
                &["cleanup-1"][..],
            ),
            (
                "Ollama, two models",
                r#"{"object":"list","data":[{"id":"qwen3:4b","object":"model","created":1,"owned_by":"library"},{"id":"llama3.2:latest","object":"model","created":2,"owned_by":"library"}]}"#,
                &["qwen3:4b", "llama3.2:latest"][..],
            ),
            ("no models", r#"{"object":"list","data":[]}"#, &[][..]),
        ] {
            let got = parse_model_list(body).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(got, want, "{name}");
        }
    }

    /// Nothing usable: an empty reply, whitespace, and the fences models emit
    /// when they have nothing to say. All clean to the empty string, which is
    /// what the injection site refuses.
    #[test]
    fn nothing_usable_cleans_to_empty() {
        for reply in [
            "",
            "   ",
            "\n\t\n",
            "\r\n",
            "```\n```",
            "```bash\n\n```",
            "```\n\n```",
        ] {
            assert_eq!(
                clean_llm_output(reply),
                "",
                "{reply:?} holds no usable text"
            );
        }
    }
}
