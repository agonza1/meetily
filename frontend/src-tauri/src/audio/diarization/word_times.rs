use serde::{Deserialize, Serialize};

/// UTF-16 offset, recording-relative seconds, and an optional boundary speaker hint.
pub(crate) type TranscriptWordStart = (usize, f64, Option<String>);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct WordTime {
    pub byte: usize,
    pub sample: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct TextBoundWordTimes {
    source_sha256: [u8; 32],
    words: Vec<WordTime>,
}

impl TextBoundWordTimes {
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn new(text: &str, words: Vec<WordTime>) -> Self {
        Self {
            source_sha256: Self::digest(text),
            words,
        }
    }

    fn digest(text: &str) -> [u8; 32] {
        let mut bytes = [0; 32];
        bytes.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref());
        bytes
    }

    pub(crate) fn for_text(&self, text: &str) -> Option<&[WordTime]> {
        (self.source_sha256 == Self::digest(text)).then_some(self.words.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_changing_replacement_rejects_even_valid_utf8_offsets() {
        let original = "Acme ships";
        let corrected = "Acme Corporation ships";
        let next_speaker = WordTime {
            byte: 4,
            sample: 32000,
        };
        let timing = TextBoundWordTimes::new(original, vec![next_speaker.clone()]);
        assert!(corrected.is_char_boundary(next_speaker.byte));
        assert!(timing.for_text(corrected).is_none());
        assert_eq!(timing.for_text(original).unwrap(), &[next_speaker]);
    }
}
