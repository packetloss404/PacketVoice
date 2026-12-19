//! Whisper artifact / noise-token filtering.
//!
//! Port of `Transcriber._filter_artifacts` from `src/vibetotext/transcriber.py`
//! (and the C# `WhisperTranscriber.FilterArtifacts`). Whisper occasionally emits
//! bracketed pseudo-tokens such as `[BLANK_AUDIO]`, `[silence]`, or `[inaudible]`
//! when there is little or no speech; these must be stripped before the text is
//! pasted or stored.

/// Bracketed artifact tokens to drop (matched case-insensitively, ignoring any
/// surrounding whitespace inside the brackets).
///
/// Superset of the Python/C# list (`end`, `blank_audio`, `silence`, `music`,
/// `applause`) plus the additional tokens called out for this port
/// (`inaudible`, `no_speech`).
const ARTIFACT_TOKENS: &[&str] = &[
    "end",
    "blank_audio",
    "silence",
    "music",
    "applause",
    "inaudible",
    "no_speech",
    "no speech detected",
    "noise",
];

/// Tokens whisper also writes in parentheses. `(end)` and `(noise)` are left
/// alone because people do dictate those.
const PAREN_ARTIFACT_TOKENS: &[&str] =
    &["blank_audio", "silence", "music", "inaudible", "no_speech"];

/// Remove bracketed Whisper artifacts and collapse the resulting whitespace.
///
/// Equivalent to the Python regex pipeline:
/// `re.sub(r'\[(?:end|blank_audio|silence|music|applause)\]', '', text, IGNORECASE)`
/// followed by `re.sub(r'\s+', ' ', text).strip()` — extended with the
/// `inaudible` / `no_speech` tokens and tolerant of inner whitespace
/// (e.g. `[ blank audio ]` / `[no speech]`).
pub fn filter(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < text.len() {
        let group = match bytes[i] {
            b'[' => Some((']', ARTIFACT_TOKENS)),
            b'(' => Some((')', PAREN_ARTIFACT_TOKENS)),
            _ => None,
        };
        if let Some((closer, tokens)) = group {
            if let Some(close) = text[i + 1..].find(closer) {
                let inner = &text[i + 1..i + 1 + close];
                if is_artifact(inner, tokens) {
                    // Skip the entire bracketed token.
                    i += 1 + close + 1;
                    continue;
                }
            }
        }
        // Not an artifact bracket: keep this character.
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    let cleaned = collapse_whitespace(&out);
    if is_numeric_hallucination(&cleaned) {
        tracing::warn!("discarding numeric noise (likely silence)");
        return String::new();
    }
    cleaned
}

/// Is this the long run of numbers whisper tends to invent over silence?
///
/// Short text is always kept, so dictating `192.168.1.1` works, and a single
/// real word is enough to keep a longer transcript.
fn is_numeric_hallucination(text: &str) -> bool {
    const MIN_CHARS: usize = 24;

    let total = text.chars().count();
    if total < MIN_CHARS {
        return false;
    }
    let has_word = text.split_whitespace().any(|token| {
        token
            .chars()
            .zip(token.chars().skip(1))
            .any(|(a, b)| a.is_alphabetic() && b.is_alphabetic())
    });
    if has_word {
        return false;
    }
    let numeric = text
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        .count();
    numeric as f64 / total as f64 > 0.6
}

/// Is the inner text of a `[...]` group one of the known artifact tokens?
///
/// Comparison is case-insensitive and ignores spaces/underscores so that both
/// `[BLANK_AUDIO]` and `[blank audio]` are recognized.
fn is_artifact(inner: &str, tokens: &[&str]) -> bool {
    let squash = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace() && *c != '_')
            .flat_map(|c| c.to_lowercase())
            .collect()
    };
    let normalized = squash(inner);
    tokens.iter().any(|tok| normalized == squash(tok))
}

/// Collapse runs of whitespace into single spaces and trim the ends, matching
/// `re.sub(r'\s+', ' ', text).strip()`.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_blank_audio_case_insensitive() {
        assert_eq!(filter("[BLANK_AUDIO]"), "");
        assert_eq!(filter("[blank_audio]"), "");
        assert_eq!(filter("[Blank_Audio]"), "");
    }

    #[test]
    fn drops_each_known_artifact() {
        for tok in [
            "[end]",
            "[silence]",
            "[music]",
            "[applause]",
            "[inaudible]",
            "[no_speech]",
        ] {
            assert_eq!(filter(tok), "", "token {tok} should be filtered");
        }
    }

    #[test]
    fn keeps_real_text_around_artifacts() {
        assert_eq!(filter("hello [silence] world"), "hello world");
        assert_eq!(filter("ship it [blank_audio]"), "ship it");
        assert_eq!(filter("[silence] start of speech"), "start of speech");
    }

    #[test]
    fn collapses_whitespace_and_trims() {
        assert_eq!(filter("  hello   world  "), "hello world");
        assert_eq!(filter("a [silence]  b"), "a b");
    }

    #[test]
    fn tolerates_inner_whitespace_variants() {
        assert_eq!(filter("[ blank audio ]"), "");
        assert_eq!(filter("[no speech]"), "");
    }

    #[test]
    fn leaves_non_artifact_brackets_intact() {
        assert_eq!(filter("see [1] for details"), "see [1] for details");
        assert_eq!(filter("array[0] = x"), "array[0] = x");
    }

    #[test]
    fn drops_parenthesized_sound_labels_only() {
        assert_eq!(filter("(silence) hello (Music)"), "hello");
        assert_eq!(filter("(blank audio)"), "");
        assert_eq!(
            filter("see (end) of file (noise)"),
            "see (end) of file (noise)"
        );
    }

    #[test]
    fn drops_long_numeric_noise_but_keeps_dictated_numbers() {
        assert_eq!(filter("-1.0e-5 -2.3e-6 -4.1e-7 -8.8e-9"), "");
        assert_eq!(filter("192.168.1.1"), "192.168.1.1");
        let ports = "port 8080 3000 5432 1234 9999";
        assert_eq!(filter(ports), ports);
    }

    #[test]
    fn empty_input_yields_empty_output() {
        assert_eq!(filter(""), "");
        assert_eq!(filter("   "), "");
    }
}
