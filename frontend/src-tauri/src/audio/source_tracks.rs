use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const CAPTURE_CLOCK_FILE: &str = "source_tracks.wav";
#[cfg(target_os = "macos")]
const MIXER_CLOCK_FILE: &str = "source_tracks_mixer_clock.wav";
#[cfg(target_os = "macos")]
pub(super) const FILE_NAME: &str = MIXER_CLOCK_FILE;
#[cfg(not(target_os = "macos"))]
pub(super) const FILE_NAME: &str = CAPTURE_CLOCK_FILE;
pub(super) const RATE: u32 = 48_000;
pub(super) const HEADER_BYTES: usize = 44;
pub(super) const FRAME_BYTES: u32 = 8;
pub(super) const BLOCK_SAMPLES_16K: u64 = 320;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activity { Mic, System, Both, Quiet }

pub(super) fn capture_clock_path(audio: &Path) -> std::path::PathBuf {
    // macOS preserves the channels fed to its mixer. Variable callback delivery
    // makes their relative capture times unsuitable for speaker identity decisions.
    audio.with_file_name(CAPTURE_CLOCK_FILE)
}

pub(super) fn open_aligned(path: &Path, mixed_seconds: f64) -> Option<(BufReader<File>, usize)> {
    let file = File::open(path).ok()?;
    let bytes = u32::try_from(file.metadata().ok()?.len().checked_sub(HEADER_BYTES as u64)?).ok()?;
    let frames = bytes / FRAME_BYTES;
    if bytes % FRAME_BYTES != 0 || bytes > u32::MAX - 36 || frames > 7200 * RATE
        || (f64::from(frames) / f64::from(RATE) - mixed_seconds).abs() > 0.025 {
        return None;
    }
    let mut file = BufReader::new(file);
    let mut h = [0; HEADER_BYTES];
    file.read_exact(&mut h).ok()?;
    if h != header(bytes) { return None; }
    Some((file, frames as usize))
}

pub(super) fn activity(path: &Path, mixed_seconds: f64, cancelled: impl Fn() -> bool) -> Option<Vec<Activity>> {
    let (mut file, frames) = open_aligned(path, mixed_seconds)?;
    const BLOCK: usize = BLOCK_SAMPLES_16K as usize * 3;
    let mut block = [0; BLOCK * FRAME_BYTES as usize];
    let mut activity = Vec::with_capacity(frames / BLOCK);
    for _ in 0..frames / BLOCK {
        if cancelled() { return None; }
        file.read_exact(&mut block).ok()?;
        let mut energy = [0.0; 2];
        for frame in block.chunks_exact(FRAME_BYTES as usize) {
            for (sum, sample) in energy.iter_mut().zip(frame.chunks_exact(4)) {
                let sample = f32::from_le_bytes(sample.try_into().ok()?);
                if !sample.is_finite() || sample.abs() > 8.0 { return None; }
                *sum += sample * sample / BLOCK as f32;
            }
        }
        let [m, s] = energy;
        const STRONG: f32 = 0.0001;
        const QUIET: f32 = 0.000004;
        activity.push(if m >= STRONG && s < QUIET { Activity::Mic }
            else if s >= STRONG && m < QUIET { Activity::System }
            else if m >= STRONG && s >= STRONG { Activity::Both }
            else { Activity::Quiet });
    }
    (activity.contains(&Activity::Mic) && activity.contains(&Activity::System)).then_some(activity)
}

// IEEE float stereo: channel 0 is microphone, channel 1 is system audio.
// One file publishes the two channels together and never becomes the default player input.
pub(super) struct SourceTracks {
    output: BufWriter<File>,
    bytes: u32,
}

fn header(bytes: u32) -> [u8; HEADER_BYTES] {
    float_wav_header(bytes, 2, RATE)
}

pub(super) fn float_wav_header(bytes: u32, channels: u16, rate: u32) -> [u8; HEADER_BYTES] {
    let mut h = *b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x03\0\x02\0\0\0\0\0\0\0\0\0\x08\0\x20\0data\0\0\0\0";
    h[4..8].copy_from_slice(&(bytes + 36).to_le_bytes());
    let frame_bytes = channels * 4;
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * u32::from(frame_bytes)).to_le_bytes());
    h[32..34].copy_from_slice(&frame_bytes.to_le_bytes());
    h[40..44].copy_from_slice(&bytes.to_le_bytes());
    h
}

impl SourceTracks {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let mut output = BufWriter::new(File::create(path)?);
        output.write_all(&header(0))?;
        Ok(Self { output, bytes: 0 })
    }

    pub(super) fn append(&mut self, mic: &[f32], system: &[f32]) -> io::Result<()> {
        let end = u32::try_from(u64::from(self.bytes) + mic.len() as u64 * u64::from(FRAME_BYTES))
            .ok().filter(|end| *end <= u32::MAX - 36);
        let Some(end) = end.filter(|_| mic.len() == system.len()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid source frame count"));
        };
        let mut block = [0u8; 8192];
        for (mic, system) in mic.chunks(1024).zip(system.chunks(1024)) {
            for ((m, s), frame) in mic.iter().zip(system).zip(block.chunks_exact_mut(8)) {
                frame[..4].copy_from_slice(&m.to_le_bytes());
                frame[4..].copy_from_slice(&s.to_le_bytes());
            }
            self.output.write_all(&block[..mic.len() * 8])?;
        }
        self.bytes = end;
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        self.output.seek(SeekFrom::Start(0))?;
        self.output.write_all(&header(self.bytes))?;
        self.output.flush()?;
        self.output.get_ref().sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn mixer_clock_tracks_are_saved_but_not_used_as_speaker_identity_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut writer = SourceTracks::new(&path).unwrap();
        writer.append(&[0.25; 960], &[0.0; 960]).unwrap();
        writer.append(&[0.0; 960], &[0.50; 960]).unwrap();
        writer.finish().unwrap();
        assert_eq!(activity(&path, 0.04, || false).unwrap(), [Activity::Mic, Activity::System]);
        let capture_clock = capture_clock_path(&dir.path().join("audio.mp4"));
        assert!(activity(&capture_clock, 0.04, || false).is_none());
    }

    #[test]
    fn source_file_round_trips_and_rejects_misaligned_or_interrupted_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut writer = SourceTracks::new(&path).unwrap();
        writer.append(&[0.25; 960], &[0.0; 960]).unwrap();
        writer.append(&[0.0; 960], &[0.5; 960]).unwrap();
        assert!(writer.append(&[0.0], &[]).is_err());
        assert!(activity(&path, 0.04, || false).is_none());
        writer.finish().unwrap();
        assert_eq!(activity(&path, 0.04, || false).unwrap(), [Activity::Mic, Activity::System]);
        assert!(activity(&path, 0.08, || false).is_none());
        assert!(activity(&path, 0.04, || true).is_none());
        assert_eq!(std::fs::metadata(path).unwrap().len(), 44 + 1920 * 8);
    }
}
