# Configuration

whisrs reads `~/.config/whisrs/config.toml` (permissions `0600`). `whisrs setup` writes a
working one, and `whisrs config` edits every key in a full-screen editor. This page explains
how the features fit together.

The daemon reads the config only when it starts. After editing the file by hand, run
`whisrs restart`. `whisrs config` restarts the daemon after a save when it is idle (`r`
restarts it later).

## Full config reference

Every key, with its type and default, is in [config-reference.md](config-reference.md), one
table per section. A small config that dictates through Groq, with whisrs's own hotkeys,
command mode and read-aloud (every key left out takes its default):

```toml
[general]
backend = "groq"          # the default; see "Batch and streaming backends" below
language = "en"           # the default; "auto" detects it

[groq]
api_key = "gsk_..."       # example; or set WHISRS_GROQ_API_KEY and leave it out

[hotkeys]                 # no hotkey is bound by default
toggle = "Super+Shift+W"  # example: start and stop dictation
cancel = "Super+Shift+D"  # example

[llm]                     # command mode, [[llm_commands]], post-processing
api_key = "sk-..."        # OpenAI key for gpt-6-luna

[tts]
enabled = true            # read-aloud is off by default; groq is its default backend
```

## Batch and streaming backends

Streaming backends type as you talk by default. These include `deepgram-streaming`,
`openai-realtime`, `openai-compatible-realtime` and the [offline models](#offline-models)
that transcribe phrase by phrase. Batch backends (`groq`, `openai`, `deepgram`, `asr-sidecar`
and `local-whisper` with `segmentation = "none"`) transcribe the whole recording after you stop.

- **Auto-stop.** Streaming dictation stops after `[general] silence_timeout_ms` of silence
  once you spoke. Batch dictation stops on a second press. Command mode, `[[llm_commands]]`
  and agent turns auto-stop on every backend. A session in which you never speak records
  until the second press or `whisrs cancel`.
- **Post-processing.** Streaming dictation ignores `[general] llm_post_process` and
  `whisrsd` warns at startup. An `[[llm_commands]]` hotkey rewrites on any backend.
- **Held modifiers.** whisrs never types while Super, Alt, Ctrl or Shift is held, which it
  sees through `/dev/input` (the `input` group; without access it types at once). A batch
  dictation waits up to `[input] modifier_wait_ms`, then copies the rest to the clipboard; a
  streaming one waits for the release however long it takes (`whisrs cancel` ends the wait).
- **Upload size.** A batch cloud backend gets the whole dictation as WAV, about 32 kB per
  second of speech, so on a slow uplink sending it is most of the wait after you stop.
  `[audio] upload_format = "opus"` sends about a tenth of the bytes (to `asr-sidecar` only
  if your server reads Ogg); `whisrsd` warns when it does nothing.
- **Rate limits.** Batch dictation waits out a rate limit for up to a minute, and resends once
  when the connection breaks, then saves the audio for `whisrs transcribe-recovery`.
- **local-whisper with `segmentation = "none"`** types nothing until you stop, then waits
  for the whole dictation to decode (a few seconds per minute of speech on a GPU, longer on
  a CPU). Command mode and `[[llm_commands]]` always take this batch path.

## Hotkeys

Bind `whisrs toggle`, `whisrs cancel` and the other commands in your compositor, or let
whisrs listen for its own global hotkeys in `[hotkeys]`, `[[llm_commands]]` and `[[agents]]`.

- A hotkey is modifiers (`Super`, `Alt`, `Ctrl`, `Shift`) and a key: `A`-`Z`, `0`-`9`,
  `F1`-`F24`, `Space`, `Enter`, `Escape`, `Tab`, `Backspace`, `Delete`, `Insert`, `Home`,
  `End`, `PageUp`, `PageDown`, `Up`, `Down`, `Left`, `Right`, `ScrollLock` or `Pause`.
- At least one modifier is needed, except for `ScrollLock`, `Pause` and `F13`-`F24`, which
  fire alone only while no modifier is held. The modifiers must match exactly.
- Keys are not grabbed: the press still reaches the focused window. Two bindings on one
  combo both fire, and whisrs warns at startup. Keys are
  [physical positions](troubleshooting.md#hotkey-keys-are-physical-positions-not-layout-characters),
  not the characters of your layout.
- A mouse button binds alone, and modifiers on a separate keyboard do not stop it: `MouseMiddle`,
  `MouseSide` (back thumb button), `MouseExtra` (forward), `MouseForward`, `MouseBack` (few mice
  send these two). Not grabbed: middle click pastes, thumb buttons page back and forward.

### Push-to-talk

`[hotkeys] hold = "ScrollLock"` dictates while held: the press starts, the release stops and
transcribes, and a pause does not stop it. A release within 300 ms cancels, and so does any other
key pressed on the same keyboard meanwhile (a shortcut); only text a streaming backend typed
already stays. It starts only from idle and ends only its own dictation. Bound to a key's press and
release (Hyprland `bindr`, sway `bindsym --release`), `whisrs hold start` and `stop` start and stop
it with no tap or shortcut cancel, and a pause stops it as it stops a toggle; `cancel` cancels.

## Typing

The default `[input] backend = "auto"` uses the Wayland virtual keyboard or falls back to uinput.

- `backend = "xtest"` (X11 only, never picked by `auto`) needs no `/dev/uinput` access.
  It supports `key_delay_ms = 0`, temporarily turns off Caps Lock and pastes characters
  missing from the active layout. It refuses Xwayland and XKB options that move Ctrl or Shift.
- `xtest_spare_keycodes = true` lets XTEST type missing characters on unused keycodes,
  preserving the clipboard and layout. All X clients see the temporary keymap changes.
  If the text needs more spare keys than available, each extra group takes about 150 ms.
- IBus 1.5.29 (Ubuntu 24.04, Mint 22) can reorder XTEST punctuation and spaces in non-ASCII text even with a delay.
  Use IBus 1.5.35, stop IBus, set `GTK_IM_MODULE=gtk-im-context-simple` or set `paste = true`.
- `key_delay_ms` sets the pause after each key press and release (default 2 ms).
  Try 4 to 10 ms if an app drops characters. uinput waits at least 1 ms.
- `paste = true` pastes once at stop to avoid garbled text with input methods and [non-US layouts](troubleshooting.md#garbled-output--wrong-characters-on-non-us-layouts).
  On a backend error, whisrs warns if notifications are on. Stop to paste partial text or run `whisrs cancel` to discard it.
  whisrs restores the clipboard after Ctrl+V (Ctrl+Shift+V in recognized terminals) and types if it cannot read it as text.
- `clipboard_fallback = true` also copies the text (only the remainder if a held modifier stopped typing).
- `clipboard_only = true` always copies instead of typing or pasting. `whisrs cancel` never copies.

**Drafts.** In `whisrs config`, choose **Typing > drafts** for Lemonade or `deepgram-streaming`.
Leave `paste` and `clipboard_only` off. The input method shows the latest words in a popup.
Only final phrases enter the field, and cancelling or leaving the field dismisses the draft.

- `drafts = "ibus"` uses the IBus panel. Install [whisrs.xml](../contrib/ibus/whisrs.xml) in `/usr/share/ibus/component/`
  and log out and back in. On GNOME add **English > English (Whisrs)** in Settings > Keyboard > Input Sources.
  Select Whisrs before focusing a text field.
- `drafts = "fcitx5"` uses the [addon](../contrib/fcitx5) with your current input method. Build from the whisrs
  source with CMake, C++20 and Fcitx 5.1.22 or newer development headers (Core and D-Bus).
  Run `cmake -S contrib/fcitx5 -B target/fcitx5 -DFCITX_INSTALL_USE_FCITX_SYS_PATHS=ON`,
  `cmake --build target/fcitx5` and `sudo cmake --install target/fcitx5`. Restart Fcitx 5.

Run `whisrs restart` after setup. If drafts are unavailable at the start, whisrs types as usual.

## Terminal detection

In a recognized terminal, whisrs prevents line breaks from running commands and uses terminal shortcuts.

- Command mode clears the prompt with Ctrl+A then Ctrl+K. Avoid it in a TUI or GNU Screen, which uses Ctrl+A as its prefix.
- Dictated line breaks become spaces. whisrs refuses multi-line LLM replies. With history on, recover them with [`whisrs log`](#what-happens-to-the-llms-reply).
- If the primary selection is empty, whisrs tries Ctrl+Shift+C (unbound in stock xterm and urxvt).
- With `paste = true`, whisrs sends Ctrl+Shift+V. It uses the same shortcut for characters missing
  from your layout unless Ctrl+Shift switches layouts. Then it sends Ctrl+V, which terminals can miss.

With `clipboard_only = true`, only the copy shortcut applies. If whisrs can't read the window class,
as on [GNOME Wayland](../README.md#supported-environments), it leaves line breaks intact even in terminals.

On KDE Plasma 6 (Wayland), dictation and named LLM commands ask KWin to refocus the original window
by ID before typing begins. Command mode uses the current window. A temporary script reads the active
window's ID and class on demand, skips titles and leaves settings unchanged. No plugin is needed.

For dictation on Ratspace 0.5, keep `ratspace` on the daemon's PATH. If you switch tabs or splits,
the original built-in terminal pane receives the text without taking focus back. Graphical apps
regain focus before delivery. If whisrs loses track of the target, it stops sending text.

`[input] terminal_classes` adds whole window classes, ignoring case. List only terminals such as
`kitty-dropdown`. In other apps Ctrl+A, Ctrl+K can empty the field and Ctrl+Shift+C can open DevTools.
Read the class with `hyprctl activewindow`, `niri msg focused-window`, `swaymsg -t get_tree` (`app_id`
or `window_properties.class`), `umbriel focused-window` (`app_id`) or `xprop WM_CLASS` (second string).
`RUST_LOG=debug whisrsd` logs the class and match in `is_terminal_class(...)`, including on KDE.

## LLM commands

Set `[llm] api_url` to an OpenAI-compatible `/chat/completions` URL. A [llama.cpp](#a-local-model),
Ollama or LM Studio server at `localhost`, `127.0.0.1` or `[::1]` needs no key.

- **Command mode** (`whisrs command`, `[hotkeys] command`) rewrites the selection:
  highlight some text, press the key and say what to do with it ("make this formal"). It
  reads the primary selection, else a simulated Ctrl+C, and refuses with "no text selected"
  when both come up empty.
- **`[[llm_commands]]`**: each entry has its own hotkey (or `whisrs llm-command <name>`).
  Dictate, the LLM applies the entry's `instruction`, and the result is typed.
- **`[general] llm_post_process = true`** runs every batch dictation through
  `llm_instruction`, a cleanup pass by default. If the LLM fails, times out (30 s; command
  mode and entries wait 2 minutes) or returns nothing, the raw transcript is typed.
  `whisrs log` tags a rewritten one `<backend>+llm`.

An entry's `set_hotkey` (or `whisrs llm-command-set <name>`) makes the selected text its new
instruction, saved to the file and applied at once. Write an instruction that names the
dictated text ("the following text") and pins the output ("Return only ..., no
explanations"): small local models otherwise echo it or add comments.

```toml
[[llm_commands]]
name = "translate-de"
hotkey = "Super+Shift+T"
set_hotkey = "Super+Shift+Alt+T"
instruction = "Translate the following text into German. Return only the translation, with no explanations and no quotes."
```

### A local model

Run llama.cpp's `llama-server` locally with thinking off to avoid post-processing timeouts.

```sh
llama-server -hf nvidia/NVIDIA-Nemotron-3.5-Bolt-E2B-2GB:Q4_K_M --reasoning off -c 16384 --port 8080
```

On Vulkan, add `--backend-sampling` for faster replies. For less memory, use
`-hf unsloth/Qwen3-4B-Instruct-2507-GGUF:Q4_K_M`. In `whisrs config`, pick "llama.cpp
server on this machine" for `[llm] api_url`, then choose a model from the server's list.

The preset enables **Manage llama-server automatically** across [profiles](#profiles)
unless you opted out. Turn it off for shared or manually run servers. Upgrades leave it unset.

### Generate text with no selection

Command mode needs a selection. To **write new text** where there is nothing to select, use
an `[[llm_commands]]` entry with a generic instruction. That path never reads the selection
or the clipboard: press the key, say what you want, and the result is typed at the cursor.

```toml
[[llm_commands]]
name = "ask"
hotkey = "Super+Shift+B"
instruction = "Treat the following text as a request and output only what is asked. Output the requested artifact itself, with no preamble, no explanation and no code fences."
```

Press `Super+Shift+B`, say "the command to install steam on arch linux", press again (or
stop talking), and `sudo pacman -S steam` is typed; a compositor can run `whisrs llm-command ask`.

### What happens to the LLM's reply

The reply of `whisrs command` and every `[[llm_commands]]` entry is typed at the cursor:

- **A wrapping code fence is removed.** When the whole reply is one fenced block, the body
  is typed. A reply with several fenced blocks is left as it came. No key turns this off,
  so an instruction that asks for a fenced block cannot get one.
- **A multi-line reply is refused in a [terminal](#terminal-detection)**, where a line
  break is an Enter that would run a command. The text goes to the history, so `whisrs log`
  prints it (with `[general] history = false` it is discarded). The "not typed"
  notification shows even with `[general] notify = false`.
- The refusal holds with `[input] paste = true` (whisrs cannot see whether the program
  takes a bracketed paste); `clipboard_only = true` copies the reply, line breaks and all.

Control characters such as Escape are removed from all text whisrs types, pastes or copies.

## Offline models

`local-whisper` and `local-transcribe` transcribe on your machine, with no key and no audio
sent; a [GPU build](gpu-acceleration.md) runs them on the GPU. `local-whisper` runs
whisper.cpp in `whisrsd`, and `local-transcribe` runs the models below in `whisrs-engine`, a
worker `whisrsd` starts beside itself ([errors](troubleshooting.md#local-transcribe-errors)).

| `[local-transcribe] model` | Languages | Vocabulary | Size | License |
|---|---|---|---|---|
| `parakeet-unified-en` | en | Yes | 731 MB | NVIDIA Open Model License |
| `cohere-2-nano` | ar, de, el, en, es, fr, it, ja, ko, nl, pl, pt, vi, zh | No | 528 MB | Apache-2.0 |
| `parakeet-v3` | bg, cs, da, de, el, en, es, et, fi, fr, hr, hu, it, lt, lv, mt, nl, pl, pt, ro, ru, sk, sl, sv, uk | Yes | 740 MB | CC-BY-4.0 |
| `cohere-2` | the 14 of `cohere-2-nano` | No | 1.4 GB | Apache-2.0 |

- `whisrs setup` downloads the model into `~/.local/share/whisrs/models/` and checks its
  sha256. Any other `model` is the full path of a `.gguf` file (`~/` works), used as it is.
- Unset, `model` follows `[general] language`: `parakeet-unified-en` for `en`,
  `cohere-2-nano` for `auto`, else the first of `cohere-2-nano` and `parakeet-v3` that lists
  it. A language none of them lists needs `local-whisper`.
- `[general] vocabulary` reaches only the models marked Yes; `prompt` reaches none of them.

## ASR sidecar servers

The `asr-sidecar` backend posts to any server that speaks OpenAI's
`/v1/audio/transcriptions`, on your machine or hosted: LiteLLM, Speaches, or one you wrote.
What it sends is in the [sidecar contract](../contrib/asr-sidecars/README.md), beside local
recipes for Nemotron, Parakeet, Moonshine and VibeVoice. `api_key` is sent as a bearer
token, for a gateway that needs one. See [provider options](../contrib/asr-sidecars/README.md#provider-options).

### OpenRouter

[OpenRouter](https://openrouter.ai/) serves hosted speech-to-text models from several
providers behind one OpenAI-compatible endpoint, so `asr-sidecar` reaches them as they are:

```toml
[general]
backend = "asr-sidecar"

[asr-sidecar]
url = "https://openrouter.ai/api/v1/audio/transcriptions"
model = "microsoft/mai-transcribe-2"
api_key = "sk-or-..."   # or leave it out and set WHISRS_ASR_SIDECAR_API_KEY
```

| `model` | Note |
|---|---|
| `microsoft/mai-transcribe-2`, `microsoft/mai-transcribe-2.5` | [Provider options](../contrib/asr-sidecars/README.md#provider-options) |
| `elevenlabs/scribe-v2` | |
| `mistralai/voxtral-mini-transcribe-3-0` | compact |
| `nvidia/nemotron-3.5-transcribe` | open-weight |
| `qwen/qwen3-asr-1.7b` | 30 languages |
| `openai/whisper-large-v3-turbo` | what whisrs sends while `model` is unset |

- No speech-to-text model is free, and OpenRouter picks the provider, so a request can
  cost more than the list price. `whisrs setup` and `whisrs config` list every model with
  its price, and `t` there checks the key without sending audio.
- `[general] vocabulary` and `prompt` do nothing there: OpenRouter ignores `hotwords`, and
  whisrs warns when one is set.

Read-aloud reaches OpenRouter's voices through `tts-sidecar`:

```toml
[tts]
enabled = true
backend = "tts-sidecar"
url = "https://openrouter.ai/api/v1/audio/speech"
api_key = "sk-or-..."   # tts-sidecar sends no other key
```

`whisrs config` lists each model with its voices and price; unset, `voice` is the model's own.

### Realtime servers

`openai-compatible-realtime` uses OpenAI Realtime transcription events over a WebSocket.
With `profile = "lemonade"`, whisrs removes line breaks from drafts and completed phrases,
while `"llamacpp"` streams words as they arrive. A llama.cpp server running Voxtral Realtime
listens on `ws://localhost:<port>/v1/realtime`. On a server slower than real time,
typing lags behind your speech and the last words arrive after you stop.

Lemonade finalizes each phrase at a pause with `turn_detection = "server-vad"`, while
`"manual-commit"` waits until you stop or [auto-stop](#batch-and-streaming-backends) fires.
`whisrs setup` fills in `ws://localhost:12345/realtime`. Load the model after `pull` or Lemonade returns empty text.
Enable [live drafts](#typing) with IBus or Fcitx 5, or use [whisrs-ibus](https://github.com/deebot/whisrs-ibus) on GNOME.

The `lemonade` profile also works with NVIDIA's Nemotron 3.5 ASR Streaming in
[`nemo-speech`](../contrib/asr-sidecars/nemo-speech/). Run it with `--endpointing` to finalize each phrase at a pause.

## Read aloud

`[tts] enabled = true` turns on spoken agent replies and `whisrs speak` (alias `read`).
Press once to read the selection and again to stop. Use `--text "..."` for text or `--text -` for stdin.

Open **Read aloud** in `whisrs setup` or `whisrs config`. Press `t` on model, voice, speed or
volume to hear a sample before saving. Try `speed = 1.25` for 25% faster speech or `volume = 0.7`
for quieter speech in `[tts]`. Both apply to agent replies and leave audio cues unchanged.

| `backend` | Default model and voice | Key |
|---|---|---|
| `groq` (default) | `canopylabs/orpheus-v1-english`, `autumn` | `[groq]` |
| `deepgram` | `aura-2-thalia-en` (the voice is in the model) | `[deepgram]` |
| `tts-sidecar` | `kokoro`, `af_heart` (a local server); on [OpenRouter](#openrouter), `hexgrad/kokoro-82m` | `[tts] api_key` only |

`[tts] api_key` overrides the provider key. Clear it, `model` and `voice` before switching from `openai`.
`tts-sidecar` uses an OpenAI-compatible server, by default Kokoro-FastAPI at
`http://127.0.0.1:8880/v1/audio/speech`. Speech and cues use the default output device.

### Read-aloud in Arabic

For Saudi Arabic on Groq, set `model = "canopylabs/orpheus-arabic-saudi"` and change `voice`
from English `autumn` to `lulwa`, `noura`, `aisha` (female), `abdullah`, `fahad` or `sultan` (male).
For `400 model_terms_required`, a Groq admin must [accept the terms](https://console.groq.com/playground?model=canopylabs%2Forpheus-arabic-saudi) once.

## Agent mode

Agent mode lets you talk to a coding agent (Claude Code, OpenCode, Codex or GitHub Copilot)
by voice: press an agent's hotkey, say what you want, and whisrs speaks its short reply
through `[tts]` when the turn ends. Setup, sessions and each harness are in [agents.md](agents.md).

## Choosing the microphone

`[audio] device` picks the input whisrs records from. The easiest way to choose it is the
Mic test screen (`whisrs config`, Esc to Home, Mic test): it shows each input's level live,
and `w` writes only `[audio] device`. By hand, the value is one of:

- `"default"` (or empty): the system default input, through ALSA. With the PipeWire or
  PulseAudio ALSA plugin (the usual setup) this follows the default source in your sound
  settings.
- A PulseAudio or PipeWire source name, such as
  `alsa_input.usb-Blue_Microphones_Yeti-00.analog-stereo`, from `pactl list short sources`
  (second column). The description your sound settings show works too (`wpctl status` lists
  them). A monitor source (a name ending in `.monitor`) records what your speakers play.
- An ALSA PCM name, such as `pipewire`, `plughw:1,0` or `sysdefault:CARD=PCH` (see
  `arecord -L`), also without a sound server.

Sound server sources are checked first, then ALSA names. The startup log names the device
picked; a name that matches nothing warns, lists the valid names and uses the default.

## Speech detection

`[audio] vad` controls auto-stop, which turns get sent, offline phrase breaks and speech in
recordings. With `[general] audio_feedback` on, dictation reduces the start tone when it
detects it in the mic audio. Streaming can buffer up to 150 ms of audio at the start.

- `"earshot"` (the default): a small learned voice detector. A steady fan, a hum or a key
  click is not speech, and a quiet voice is. A noise that switches on (dishes, a fan
  cycling) can count for a moment, but alone it neither arms auto-stop nor gets a dictation
  sent.
- During dictation, command mode, `[[llm_commands]]` and agent turns, a voice far under
  yours (a TV, a colleague) does not count unless it is louder than about -50 dBFS. With a
  loud mic (your speech above about -32 dBFS), a TV in the room can still count. A recording
  counts every voice.
- `"rms"`: a plain loudness test (louder than about -50 dBFS is speech). Use it if the model
  handles your mic badly; in a noisy room it may never auto-stop.

Audio that is not sent is skipped with a notification naming the reason and the level;
[Noisy room or quiet mic](troubleshooting.md#noisy-room-or-quiet-mic) explains each one.

## Recording

`whisrs recording` records your microphone and the system audio as two tracks, and after
the stop transcribes them into one timed Markdown transcript. How it works, speakers,
summaries and the MCP server are in [recording.md](recording.md).

## The vocabulary file

`[general] vocabulary` lists names and terms the backend should expect, and `prompt` gives
it free-form context, such as `"Speech is in English or Spanish. Transcribe in the language
spoken; never translate."`, which helps keep whisper from translating mixed-language speech.
With `language = "auto"`, a short clip can come back in another language: set `language`
when you know it. Groq, OpenAI, `local-whisper`, `asr-sidecar` and `openai-realtime` (with
every model but `gpt-realtime-whisper`) get both as one prompt. Deepgram takes the
vocabulary as keyterms (Nova-3 and Flux models only) and no prompt, `local-transcribe`
[depends on the model](#offline-models), and `openai-compatible-realtime` sends neither;
whisrs warns when a key goes to a backend that drops it.

Vocabulary terms can also live in `~/.config/whisrs/vocabulary.txt`, for setups where
`config.toml` is generated and read-only (Nix, chezmoi). Its path is fixed.

```
# One term per line. Blank lines and lines starting with # are skipped.
whisrs
Claude Code
NixOS
```

A term that starts with `#` is written with a leading backslash (`\#rust`); a `#` anywhere
else is literal, so `C# dev` needs nothing. At startup the file is merged into `[general]
vocabulary` (config.toml's terms first, duplicates dropped). `whisrs config` writes a
changed list back to `vocabulary.txt` whole, comments dropped.

## Word replacements

`vocabulary` only hints the model. When it still mis-hears a term the same way every time,
map the wrong text to the right one:

```toml
[replacements]
"package build" = "PKGBUILD"
"whisper s" = "whisrs"
```

Every dictation is rewritten before it is typed, copied or logged, and so is every line of
a recording's transcript. Keys match in any case, on whole words, with any spaces or
hyphens between them, so "Package-build" matches too. Quote every key: unquoted,
`node.js = "Node.js"` is a nested table, config.toml fails to parse and the daemon falls
back to its defaults.

Punctuation around a match is kept ("package build." becomes "PKGBUILD."), and values are
inserted as written. An empty value deletes the match; leave filler words to
`remove_filler_words`. Command mode and `[[llm_commands]]` instructions are left alone, and
with `llm_post_process` the LLM sees the corrected text. A streaming backend is rewritten
one typed chunk at a time, so a pause inside a multi-word key can make it miss; on
`openai-realtime` a chunk can end inside a word, so a key like "pack" can match in "package".

## Profiles

A profile in `~/.config/whisrs/profiles/<name>.toml` holds only what differs from `config.toml`.
For example, set `backend = "local-whisper"` under `[general]` in `profiles/offline.toml`.

Names use 1 to 32 of `a-z`, `0-9`, `-` and `_`, excluding `base`, `list` and `next`. Tables merge
by key and lists replace the whole list. Profiles ignore every `api_key`, `[hotkeys]`,
`[[llm_commands]]`, `[[agents]]`, `[profile_services]`, `[general] manage_llama_server` and
`[recording] dir` with a warning.

List profiles with `whisrs profile`. Switch with `whisrs profile offline`, `next`,
`[hotkeys] next_profile` or the tray menu. The daemon checks the profile and restarts unless busy.
If the profile in `$XDG_STATE_HOME/whisrs/active-profile` fails to load, whisrsd uses `base`
(`config.toml` alone). Run `whisrs status` in a terminal to see why.

With `[general] manage_llama_server = true` in `config.toml`, whisrsd starts the existing
llama-server user service for the local llama.cpp endpoint on port 8080 and stops it
for other endpoints. Profiles using the same service keep it running.

Explicit assignments in **Profile services** take priority. Assign a dedicated user service
to a profile or `base` by exact name. On startup, whisrsd starts the loaded profile's service
if needed and stops the other listed services. If the start fails, they stay running.

| Manager | `[profile_services]` in `config.toml` | Disable separate login start (optional) |
|---|---|---|
| systemd | `offline = "llama-server.service"` | `systemctl --user disable llama-server.service` |
| OpenRC | `offline = "llama-server"` | `rc-update --user del llama-server default` |

## Hooks

`[hooks]` runs each time whisrs listens: dictation, command mode, `[[llm_commands]]` and
agent voice turns. `media_auto_pause = true` pauses the MPRIS players that are playing when
it starts and resumes exactly those when it stops, so media you paused yourself stays paused.
`on_record_start` and `on_record_stop` run a shell command without waiting for it, with the
daemon's environment, and `journalctl --user -t whisrsd -f` shows its output.

## Environment variables

For transcription, `WHISRS_GROQ_API_KEY`, `WHISRS_DEEPGRAM_API_KEY`, `WHISRS_OPENAI_API_KEY`
and `WHISRS_ASR_SIDECAR_API_KEY` override the matching `api_key` in `config.toml`.
For chat, a saved `[llm] api_key` follows `api_url` across [profiles](#profiles). If the key is
empty, only `https://api.openai.com` and `https://api.groq.com` can use their own environment keys.

`RUST_LOG` sets the daemon's log level (`RUST_LOG=debug whisrsd`).

## Overlay

`[general] overlay = true` shows a small pill while you dictate, transcribe or hear text
read aloud, and the recording and transcribing notifications stay quiet (errors still show).
`[overlay]` sets its theme, size and place ([keys](config-reference.md#overlay)), and the
agents' own overlay is in [agents.md](agents.md#the-agent-overlay).

## GNOME overlay

GNOME on Wayland has no layer-shell protocol, which Hyprland and Sway use for the overlay,
so there the pill needs the bundled Shell extension:
[`contrib/gnome-shell-extension/README.md`](../contrib/gnome-shell-extension/README.md)
installs and updates it. `whisrs setup` does not replace an installed one, and an older one
ignores `[overlay] position`.
