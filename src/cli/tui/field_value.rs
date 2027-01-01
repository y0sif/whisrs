//! One ASR multipart field, edited as text outside the TOML file.
//! JSON objects and arrays get indentation for reading and editing. Nothing
//! infers a provider schema or changes the types of the submitted values.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

pub(super) struct Draft {
    _dir: tempfile::TempDir,
    pub path: PathBuf,
    initial: String,
}

impl Draft {
    pub fn new(key: &str, text: &str) -> io::Result<Self> {
        // Editors can replace the file and create backups beside it.
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let name = key
            .chars()
            .take(64)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let (initial, suffix) = match pretty(text) {
            Some(json) => (json, "json"),
            None => (text.to_owned(), "txt"),
        };
        let path = dir.path().join(format!("{name}.{suffix}"));
        fs::write(&path, format!("{initial}\n"))?;
        Ok(Self {
            _dir: dir,
            path,
            initial,
        })
    }

    pub fn changed(&self) -> io::Result<Option<String>> {
        let edited = fs::read_to_string(&self.path)?;
        // A text editor normally terminates the last line for us.
        let text = edited
            .strip_suffix("\r\n")
            .or_else(|| edited.strip_suffix('\n'))
            .unwrap_or(&edited);
        if text == self.initial || edited.strip_suffix('\n') == Some(&self.initial) {
            return Ok(None);
        }
        Ok(Some(layout(text, false).unwrap_or_else(|| text.to_owned())))
    }
}

pub(super) fn pretty(text: &str) -> Option<String> {
    layout(text, true)
}

/// Let serde validate the input, then change only whitespace outside strings.
/// Serializing a Value would reorder keys and could round provider numbers.
fn layout(text: &str, indent: bool) -> Option<String> {
    if !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut depth = 0;
    let mut quoted = false;
    let mut escaped = false;
    for c in text.chars() {
        if quoted {
            out.push(c);
            if !escaped && c == '"' {
                quoted = false;
            }
            escaped = !escaped && c == '\\';
            continue;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        if indent {
            let close = matches!(c, '}' | ']');
            if close {
                depth -= 1;
            }
            let open = out.ends_with(['{', '[']);
            if (close && !open) || (!close && (open || out.ends_with(','))) {
                out.push('\n');
                out.push_str(&"  ".repeat(depth));
            } else if out.ends_with(':') {
                out.push(' ');
            }
            if matches!(c, '{' | '[') {
                depth += 1;
            }
        }
        quoted = c == '"';
        out.push(c);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_edits_preserve_json_tokens_and_plain_text() {
        let json = r#"{"z":[0.1234567890123456789,{},true],"a":"a, \" { } \\ b"}"#;
        let draft = Draft::new("a/b", json).unwrap();
        assert_eq!(draft.path.file_name().unwrap(), "a_b.json");
        assert!(draft
            .initial
            .starts_with("{\n  \"z\": [\n    0.1234567890123456789,"));
        assert_eq!(draft.changed().unwrap(), None);
        fs::write(&draft.path, draft.initial.replace("true", "false")).unwrap();
        assert_eq!(
            draft.changed().unwrap(),
            Some(json.replace("true", "false"))
        );
        let path = draft.path.clone();
        drop(draft);
        assert!(!path.exists());

        let draft = Draft::new("any", "abc\r").unwrap();
        assert_eq!(draft.changed().unwrap(), None);
        for (paste, want) in [
            (" true  \r\n", " true  "),
            ("one\ntwo\n", "one\ntwo"),
            ("[ 1, 2 ]\n", "[1,2]"),
            ("{template}", "{template}"),
        ] {
            fs::write(&draft.path, paste).expect(paste);
            assert_eq!(
                draft.changed().expect(paste).as_deref(),
                Some(want),
                "{paste}"
            );
        }
    }
}
