use serde::{Deserialize, Serialize};

mod word_times;
pub(crate) use word_times::{TextBoundWordTimes, TranscriptWordStart, WordTime};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SpeakerText {
    pub label: String,
    pub text: String,
    pub kind: SpeakerKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    #[serde(default)]
    pub manual: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passage_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_speaker_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SpeakerKind { Speaker, Overlap, Unknown }

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod assets;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod echo;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod worker;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
mod timeline;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Turn {
    start: u64,
    end: u64,
    speaker: String,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod commands;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod voice_memory_model;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod pcm_clock;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use commands::*;
