#![cfg(test)]

// Compile the production module and its tests without linking the app or loading a model.
mod parakeet_engine {
    pub struct TimestampedResult {
        #[allow(dead_code)]
        pub text: String,
        pub tokens: Vec<String>,
        pub timestamps: Vec<f32>,
    }
}

mod diarization {
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct WordTime {
        pub byte: usize,
        pub sample: usize,
    }
}

mod ffmpeg {
    pub fn find_ffmpeg_path() -> Option<std::path::PathBuf> {
        None
    }
}

#[allow(dead_code)]
#[path = "../../src/audio/final_transcription.rs"]
mod final_transcription;
