use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct WordTime {
    pub byte: usize,
    pub sample: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SpeakerText {
    pub label: String,
    pub text: String,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod assets;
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
pub(crate) use commands::*;
