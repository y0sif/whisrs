# filler-remove

Regex-based filler word and stutter removal from transcribed speech.

## Usage

### Built-in patterns

```rust
use filler_remove::{remove_filler_words, FillerFilter};

let cleaned = remove_filler_words("um, I uh went to the store", &[]);
assert_eq!(cleaned, "I went to the store");

// `for_language` runs the English list only for `en`, the Russian one only for `ru`.
let german = FillerFilter::for_language::<&str>(&[], "de").unwrap();
assert_eq!(german.apply("Wir treffen uns um 8 Uhr"), "Wir treffen uns um 8 Uhr");
```

### Custom filler words for other languages

Built-in patterns cover English fillers and Russian hesitation sounds
("э-э-э", "эм", "ммм"), each run only for its language by `for_language`. For
other words or languages, supply your own (they replace the built-ins):

```rust
use filler_remove::remove_filler_words;

let custom = vec!["ну".to_string(), "типа".to_string()];
let cleaned = remove_filler_words("ну типа я пошёл", &custom);
assert_eq!(cleaned, "я пошёл");
```

### Stutter removal

Stutters (consecutive repeated words) are always removed regardless of the
filler list:

```rust
use filler_remove::remove_filler_words;

let cleaned = remove_filler_words("I I I went to the store", &[]);
assert_eq!(cleaned, "I went to the store");
```

### Reusing a filter on hot paths

`remove_filler_words` recompiles its regexes on every call. For per-chunk or
per-recording filtering, build a `FillerFilter` once and reuse it. The
constructor returns `Result<_, regex::Error>` so misconfigured custom words
surface as real errors instead of being silently dropped:

```rust
use filler_remove::FillerFilter;

let filter = FillerFilter::new(&["ну", "типа"]).unwrap();
for chunk in ["ну я пошёл", "типа домой"] {
    println!("{}", filter.apply(chunk));
}
```

## Installation

```sh
cargo add filler-remove
```

## License

MIT
