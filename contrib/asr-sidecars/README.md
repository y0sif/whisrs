# ASR sidecars

`whisrs` can call any local HTTP ASR service through the generic
`asr-sidecar` backend. Sidecars accept WAV audio as multipart form data and
return a JSON response with a `text` field.

## Contract

Endpoint:

```text
POST /transcribe
```

Multipart fields:

- `file`: WAV audio (Ogg Opus for dictation when the user sets
  `[audio] upload_format = "opus"`, so only for a sidecar that reads Ogg)
- `model`: model identifier
- `language`: ISO 639-1 language code; left out when the language is `auto`
- `hotwords`: optional vocabulary/context prompt

Response:

```json
{ "text": "transcribed text" }
```

This is the OpenAI `/v1/audio/transcriptions` shape, so an OpenAI-compatible
transcription server needs no wrapper: point `[asr-sidecar] url` at its full
URL. The path is whatever you configure, `/transcribe` is only the default.
whisrs sends the built-in prompt as `hotwords` rather than `prompt`, so a strict
OpenAI-compatible server ignores `[general] prompt`.

### Provider options

In `whisrs config`, open **ASR sidecar fields** and press `a` to add a field.
On OpenRouter with MAI-Transcribe 2 or 2.5, enter `provider` and choose **Clean**
to remove fillers or **Verbatim** to keep them. For complex values, Enter may
open the raw text instead. Press `e` from the field list to edit the file.

Enter other values directly, such as `true` or `{"key":"value"}`. In TOML,
quote each value as a string, as in `no_verbatim = "true"` or the example below.
whisrs sends each field once per request, including recording retries. It reserves
`file`, `model`, `language`, `hotwords`, `response_format`, `timestamp_granularities`
and `timestamp_granularities[]`.

```toml
[general]
backend = "asr-sidecar"

[asr-sidecar]
url = "https://openrouter.ai/api/v1/audio/transcriptions"
model = "microsoft/mai-transcribe-2.5"
api_key = "sk-or-..."   # or leave it out and set WHISRS_ASR_SIDECAR_API_KEY

[asr-sidecar.extra_fields]
provider = '{"options":{"azure":{"enhancedMode":{"modelOptions":{"transcribeStyle":"clean"}}}}}'
```

### Recordings

Recording chunks also send `response_format=verbose_json`,
`timestamp_granularities[]=segment` and `timestamp_granularities[]=word`.
Dictation does not. A 400 or 422 makes whisrs ask with `verbose_json` alone,
then with the plain request, and it keeps the form that worked.

The response's `segments` (`start`, `end`, `text`, optional `speaker`) and
`words` (`word`, `start`, `end`), in seconds, place the text in the
recording. Either one is enough, and whisrs cuts words into sentences:

```json
{
  "text": "Hello there. Shall we start?",
  "words": [
    { "word": "Hello", "start": 0.4, "end": 0.8 },
    { "word": "there.", "start": 0.8, "end": 1.3 },
    { "word": "Shall", "start": 1.9, "end": 2.1 },
    { "word": "we", "start": 2.1, "end": 2.2 },
    { "word": "start?", "start": 2.2, "end": 2.7 }
  ]
}
```

An answer with text only, or with one segment over 30 seconds and no words,
makes whisrs transcribe each phrase of the chunk alone. A phrase sent alone
loses the words around it, which costs accuracy, so a sidecar should return
`words` or `segments`.

## Implementations

- [`moonshine`](moonshine/): Useful Sensors Moonshine in a Python server
  (`server.py`), English only.
- [`nemo-speech`](nemo-speech/): NVIDIA Nemotron 3.5 ASR Streaming and
  Parakeet TDT v3 in `nemo-speech serve`, one prebuilt binary with no Python.
- [`parakeet`](parakeet/): NVIDIA Parakeet TDT v3 through NeMo in a Python
  server (`server.py`).
- [`vibevoice`](vibevoice/): Microsoft VibeVoice-ASR through Transformers in a
  Python server (`server.py`).

## Recommended choices

- `moonshine`: fastest lightweight CPU/low-memory English sidecar.
- `nemo-speech`: local CPU sidecar with no Python (Nemotron for live
  dictation and recordings, Parakeet for batch dictation).
- `parakeet`: recommended local GPU sidecar for high-quality multilingual
  dictation.
- `vibevoice`: heavier long-form transcription sidecar.

| Sidecar | Default model | Best for |
|---|---|---|
| `moonshine` | `UsefulSensors/moonshine-base` | Fast lightweight English dictation |
| `nemo-speech` | the loaded model (`model = ""`) | Live and batch dictation and recordings on CPU, no Python |
| `parakeet` | `nvidia/parakeet-tdt-0.6b-v3` | High-quality local GPU dictation |
| `vibevoice` | `microsoft/VibeVoice-ASR-HF` | Long-form local transcription experiments |

Each sidecar has its own README with installation and GPU notes and the
whisrs config; the Python ones also ship it as a `config.toml.example`.

## AMD ROCm note

For AMD/ROCm, PyTorch still uses `cuda:0` device spelling, but NVIDIA CUDA
driver libraries are not present. NeMo's CUDA graph decoder expects
`libcuda.so.1`, so the Parakeet sidecar disables that decoder by default. Do
not pass `--use-cuda-graph-decoder` on ROCm.
