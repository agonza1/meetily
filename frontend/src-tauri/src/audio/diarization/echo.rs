use std::{
    fs::File,
    io::{BufWriter, Read, Write},
    path::Path,
};

use super::super::source_tracks::{float_wav_header, open_aligned, FRAME_BYTES, RATE};

const ANALYSIS_RATE: usize = 16_000;
const DECIMATION: usize = RATE as usize / ANALYSIS_RATE;
const BLOCK: usize = 80 * ANALYSIS_RATE / 1000;
const COARSE_STEP: usize = 4;
const MIN_DELAY: usize = 25 * ANALYSIS_RATE / 1000;
const MAX_DELAY: usize = 280 * ANALYSIS_RATE / 1000;
const FADE: usize = 5 * ANALYSIS_RATE / 1000;

struct Echo {
    delay: usize,
    gain: f32,
}

/// Builds a separate diarization input on the mixer clock. A later copy of
/// the same waveform is subtracted, so independent speech on either lane
/// stays in the input. Neither lane implies a speaker identity.
pub(super) fn prepare(
    source: &Path,
    output: &Path,
    mixed_seconds: f64,
    cancelled: impl Fn() -> bool,
) -> Option<()> {
    let (mut source, frames) = open_aligned(source, mixed_seconds)?;
    if frames % DECIMATION != 0 {
        return None;
    }
    let samples = frames / DECIMATION;
    let mut output = BufWriter::new(File::create(output).ok()?);
    output
        .write_all(&float_wav_header(
            (samples * 4) as u32,
            1,
            ANALYSIS_RATE as u32,
        ))
        .ok()?;

    let mut lanes = [[0.0; MAX_DELAY + BLOCK]; 2];
    let mut input = [0; BLOCK * DECIMATION * FRAME_BYTES as usize];
    let mut pcm = [0; BLOCK * 4];
    let mut history = 0;
    let mut removed = false;
    for offset in (0..samples).step_by(BLOCK) {
        if cancelled() {
            return None;
        }
        let count = BLOCK.min(samples - offset);
        let bytes = &mut input[..count * DECIMATION * FRAME_BYTES as usize];
        source.read_exact(bytes).ok()?;
        for (i, frames) in bytes
            .chunks_exact(DECIMATION * FRAME_BYTES as usize)
            .enumerate()
        {
            let mut sum = [0.0; 2];
            for frame in frames.chunks_exact(FRAME_BYTES as usize) {
                for (sum, sample) in sum.iter_mut().zip(frame.chunks_exact(4)) {
                    let value = f32::from_le_bytes(sample.try_into().ok()?);
                    if !value.is_finite() || value.abs() > 8.0 {
                        return None;
                    }
                    *sum += value;
                }
            }
            for (lane, value) in lanes.iter_mut().zip(sum) {
                lane[MAX_DELAY + i] = value / DECIMATION as f32;
            }
        }

        let echo = (count == BLOCK && history == MAX_DELAY)
            .then(|| {
                [
                    delayed_copy(&lanes[0], &lanes[1]),
                    delayed_copy(&lanes[1], &lanes[0]),
                ]
            })
            .and_then(|matches| match matches {
                [Some(found), None] => Some((0, found)),
                [None, Some(found)] => Some((1, found)),
                // A compelling match in both directions can be periodic sound.
                _ => None,
            });
        removed |= echo.is_some();
        for (i, sample) in pcm[..count * 4].chunks_exact_mut(4).enumerate() {
            let at = MAX_DELAY + i;
            let copy = echo.as_ref().map_or(0.0, |(lane, echo)| {
                let fade = i.min(count - 1 - i).min(FADE) as f32 / FADE as f32;
                lanes[1 - lane][at - echo.delay] * echo.gain * fade
            });
            let mixed = lanes[0][at] + lanes[1][at];
            sample.copy_from_slice(&(mixed - copy).clamp(-1.0, 1.0).to_le_bytes());
        }
        output.write_all(&pcm[..count * 4]).ok()?;
        for lane in &mut lanes {
            lane.copy_within(count..count + MAX_DELAY, 0);
        }
        history = (history + count).min(MAX_DELAY);
    }
    output.flush().ok()?;
    removed.then_some(())
}

fn reduce(samples: &[f32; MAX_DELAY + BLOCK]) -> [f32; (MAX_DELAY + BLOCK) / COARSE_STEP] {
    let mut difference = [0.0; (MAX_DELAY + BLOCK) / COARSE_STEP];
    let mut previous = 0.0;
    for (index, chunk) in samples.chunks_exact(COARSE_STEP).enumerate() {
        let average = chunk.iter().sum::<f32>() / COARSE_STEP as f32;
        difference[index] = average - previous;
        previous = average;
    }
    difference
}

fn dot(left: &[f32], right: &[f32]) -> f32 {
    left.iter()
        .zip(right)
        .map(|(left, right)| left * right)
        .sum()
}

fn delayed_copy(
    target: &[f32; MAX_DELAY + BLOCK],
    reference: &[f32; MAX_DELAY + BLOCK],
) -> Option<Echo> {
    let target_edges = reduce(target);
    let reference_edges = reduce(reference);
    let start = MAX_DELAY / COARSE_STEP;
    let target_edges = &target_edges[start..];
    let power = dot(target_edges, target_edges);
    if power < 0.000_001 * target_edges.len() as f32 {
        return None;
    }
    let mut levels = [0.0; (MAX_DELAY + BLOCK) / COARSE_STEP + 1];
    for (i, value) in reference_edges.iter().enumerate() {
        levels[i + 1] = levels[i] + value * value;
    }
    let mut best = (0.0, 0);
    for delay in MIN_DELAY / COARSE_STEP..=MAX_DELAY / COARSE_STEP {
        let index = start - delay;
        let size = target_edges.len();
        let reference_power = levels[index + size] - levels[index];
        if reference_power < 0.000_001 * size as f32 {
            continue;
        }
        let score = dot(target_edges, &reference_edges[index..index + size])
            / (power * reference_power).sqrt();
        if score > best.0 {
            best = (score, delay * COARSE_STEP);
        }
    }
    if best.0 < 0.76 {
        return None;
    }

    // Refine the lag at the analysis rate and independently verify that the
    // broadband match also predicts the waveform we are about to remove.
    let target = &target[MAX_DELAY..];
    let target_power = dot(target, target);
    let mut matched = 0.83;
    let mut echo = None;
    for delay in (best.1 - COARSE_STEP).max(MIN_DELAY)..=(best.1 + COARSE_STEP).min(MAX_DELAY) {
        let index = MAX_DELAY - delay;
        let signal = &reference[index..index + BLOCK];
        let power = dot(signal, signal);
        let cross = dot(target, signal);
        let gain = cross / power;
        let score = cross / (target_power * power).sqrt();
        if score > matched && (0.05..=3.0).contains(&gain) {
            matched = score;
            echo = Some(Echo { delay, gain });
        }
    }
    echo
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::source_tracks::{SourceTracks, HEADER_BYTES};

    fn noise<const N: usize>(mut seed: u32) -> [f32; N] {
        std::array::from_fn(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) as f32 / 65_536.0 - 0.5) * 0.30
        })
    }

    #[test]
    fn subtracts_only_the_delayed_copy_and_keeps_the_sample_clock() {
        const N: usize = 6 * BLOCK;
        const DELAY: usize = 1275;
        let raw = noise::<N>(180);
        // Keep the reference inside the coarse search's audible band, with a
        // delay that still requires sample-rate refinement.
        let clean: [f32; N] = std::array::from_fn(|i| {
            raw[i.saturating_sub(4)..(i + 5).min(N)].iter().sum::<f32>() / 5.0
        });
        let quiet_voice = noise::<N>(291);
        let mic: Vec<_> = (0..N)
            .map(|i| {
                let duplicate = i.checked_sub(DELAY).map_or(0.0, |j| clean[j] * 0.7);
                duplicate + quiet_voice[i] * 0.15
            })
            .flat_map(|sample| [sample; DECIMATION])
            .collect();
        let system: Vec<_> = clean
            .iter()
            .flat_map(|&sample| [sample; DECIMATION])
            .collect();
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("paired.wav");
        let output = tmp.path().join("analysis.wav");
        let mut tracks = SourceTracks::new(&source).unwrap();
        tracks.append(&mic, &system).unwrap();
        tracks.finish().unwrap();

        let duration = N as f64 / ANALYSIS_RATE as f64;
        prepare(&source, &output, duration, || false).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(bytes.len(), HEADER_BYTES + N * 4);
        for i in BLOCK * 4 + FADE..BLOCK * 5 - FADE {
            let at = HEADER_BYTES + i * 4;
            let sample = f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            assert!((sample - clean[i] - quiet_voice[i] * 0.15).abs() < 0.003);
        }
        assert!(prepare(&source, &output, duration + 0.5, || false).is_none());
        assert!(prepare(&source, &output, duration, || true).is_none());
    }

    #[test]
    fn independent_voices_do_not_match_as_echoes() {
        let local = noise::<{ MAX_DELAY + BLOCK }>(659);
        let remote = noise::<{ MAX_DELAY + BLOCK }>(259);
        assert!(delayed_copy(&local, &remote).is_none());
        assert!(delayed_copy(&remote, &local).is_none());
    }
}
