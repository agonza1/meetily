//! Stitch overlapping Parakeet windows in the saved-audio pass.
use std::{
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
};

use anyhow::{ensure, Context, Result};

use super::ffmpeg::find_ffmpeg_path;
use crate::parakeet_engine::TimestampedResult;

const RATE: usize = 16_000;
const CORE: usize = 24 * RATE;
const HALF_RETRY: usize = 15 * RATE;
const LONG_LOOKBACK: usize = 18 * RATE;
const MATCH_SLOP: usize = RATE * 2 / 5;
const MAX_CORROBORATION_GAP: usize = RATE;
const MAX_CORROBORATION_DRIFT: usize = 175 * RATE / 1000;
const MIN_FALLBACK_PHRASE: usize = 3;
const STRONG_EVIDENCE: usize = 4;
const MIN_ADDITIONAL_WORDS: usize = 8;
const PRIORITY_RUN: usize = 8;
const PRIORITY_COOLDOWN: usize = 8 * CORE;

use super::diarization::WordTime;

pub(crate) type Transcript = Vec<(String, f64, f64, Vec<WordTime>)>;
pub(crate) enum SavedWindow {
    Core,
    Shifted,
}

struct Decoder(Child);

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Return text with start and end times in milliseconds. PCM memory stays bounded
/// regardless of recording length. Output is discarded if any core window fails.
pub(crate) fn transcribe_saved_audio_with_context(
    path: &Path,
    edge_seconds: usize,
    mut decode: impl FnMut(Vec<f32>, SavedWindow) -> Result<TimestampedResult>,
) -> Result<Transcript> {
    let edge = edge_seconds * RATE;
    let ffmpeg = find_ffmpeg_path().context("Audio decoder is unavailable")?;
    let mut decoder = Decoder(
        Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(path)
            .args([
                "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "f32le", "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not start audio decoder")?,
    );
    let pcm = decoder.0.stdout.take().context("No decoded audio stream")?;
    let (output, retries, recovered) = transcribe_pcm(pcm, edge, &mut decode)?;
    // A short read alone cannot distinguish a clean EOF from corrupt input.
    ensure!(
        decoder.0.wait()?.success(),
        "Could not decode the full recording"
    );
    log::info!("Saved MLX stitching: {recovered}/{retries} shifted retries accepted");
    Ok(output)
}

fn transcribe_pcm(
    mut pcm: impl Read,
    edge: usize,
    decode: &mut impl FnMut(Vec<f32>, SavedWindow) -> Result<TimestampedResult>,
) -> Result<(Transcript, usize, usize)> {
    ensure!(
        edge <= (2 * HALF_RETRY - CORE) / 2,
        "Invalid saved MLX context"
    );
    let mut output = Vec::new();
    let mut samples = Vec::with_capacity(CORE + edge * 2);
    let mut retry_prefix = Vec::new();
    let mut pending = Vec::new();
    let mut core_start = 0usize;
    let mut audio_end = 0;
    let mut retries = 0;
    let mut recovered = 0;
    let mut retry_credit = 2;
    let mut alternate_credit = 1;
    let mut next_priority = CORE;
    let mut retry_available = true;
    loop {
        let origin = core_start.saturating_sub(edge);
        let limit = core_start + CORE + edge - origin;
        let mut bytes = Vec::with_capacity((limit - samples.len()) * 4);
        (&mut pcm)
            .take(((limit - samples.len()) * 4) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() % 4 == 0, "Incomplete PCM sample");
        samples.extend(
            bytes
                .chunks_exact(4)
                .map(|s| f32::from_le_bytes([s[0], s[1], s[2], s[3]])),
        );
        let core_end = (core_start + CORE).min(origin + samples.len());
        if core_end <= core_start {
            break;
        }

        audio_end = origin + samples.len();
        let mut current = window_words(
            decode(samples.clone(), SavedWindow::Core)?,
            origin,
            audio_end,
        )?;
        if core_start != 0 {
            let overlap_end = core_start + edge; // The previous window was full.
            let (left, right, evidence, priority) =
                stitch(&pending, &current, origin, core_start, overlap_end);
            // Protect the last centered request and all alternate requests from minor disagreements.
            if (core_start / CORE) % 8 == 0 {
                retry_credit = (retry_credit + 1).min(2);
                alternate_credit = 1;
            }
            let mut cut = (left, right);
            let mut insert = Vec::new();
            let strong = evidence.len() >= STRONG_EVIDENCE;
            // A sustained omission gets one long-lookback request on its own
            // rolling cooldown, not the first-come quota for ordinary seams.
            let mut priority_credit = usize::from(core_start >= next_priority);
            let requests = if priority {
                [Some((LONG_LOOKBACK, &mut priority_credit, 0)), None]
            } else {
                [
                    Some((HALF_RETRY, &mut retry_credit, usize::from(!strong))),
                    Some((LONG_LOOKBACK, &mut alternate_credit, usize::from(!strong))),
                ]
            };
            for (lookback, credit, reserved) in requests.into_iter().flatten() {
                if !retry_available || evidence.is_empty() || *credit <= reserved {
                    continue;
                }
                let retry_origin = core_start - lookback;
                let retry_end = audio_end.min(core_start + 2 * HALF_RETRY - lookback);
                let lo = core_start.min(evidence[0].sample);
                let hi = core_start.max(evidence[evidence.len() - 1].sample);
                let left_start = pending
                    .partition_point(|w| w.sample < retry_origin + MATCH_SLOP)
                    .min(left);
                let left_candidates = &pending[left_start..left];
                let right_end = current
                    .partition_point(|w| w.sample < retry_end.saturating_sub(MATCH_SLOP))
                    .max(right);
                let right_candidates = &current[right..right_end];
                if left_candidates
                    .iter()
                    .filter(|w| w.sample < lo)
                    .take(2)
                    .count()
                    == 2
                    && right_candidates
                        .iter()
                        .filter(|w| w.sample >= hi)
                        .take(2)
                        .count()
                        == 2
                {
                    retries += 1;
                    *credit -= 1;
                    if priority {
                        next_priority = core_start + PRIORITY_COOLDOWN;
                    }
                    let mut shifted = Vec::with_capacity(retry_end - retry_origin);
                    shifted.extend_from_slice(&retry_prefix[LONG_LOOKBACK - lookback..]);
                    shifted.extend_from_slice(&samples[..retry_end - origin]);
                    match decode(shifted, SavedWindow::Shifted)
                        .and_then(|r| window_words(r, retry_origin, retry_end))
                    {
                        Ok(words) => {
                            if let Some((keep_left, skip_right, interior)) = anchored_retry(
                                left_candidates,
                                right_candidates,
                                &words,
                                &evidence,
                                lo,
                                hi,
                            ) {
                                cut = (left_start + keep_left, right + skip_right);
                                insert = words[interior].to_vec();
                                recovered += 1;
                                break;
                            }
                        }
                        // Do not keep probing a failing decoder. Primary failures still propagate.
                        Err(_) => retry_available = false,
                    }
                }
            }
            pending.truncate(cut.0);
            pending.extend(insert);
            let end = current
                .get(cut.1)
                .map_or(core_start, |word| core_start.min(word.sample));
            emit(&mut output, &pending, end);
            current.drain(..cut.1);
        }
        pending = current;
        if samples.len() < limit {
            break;
        }
        let next = core_start + CORE;
        retry_prefix.clear();
        retry_prefix
            .extend_from_slice(&samples[next - LONG_LOOKBACK - origin..next - edge - origin]);
        samples.drain(..samples.len() - edge * 2);
        core_start = next;
    }
    emit(&mut output, &pending, audio_end);
    Ok((output, retries, recovered))
}

fn milliseconds(sample: usize) -> f64 {
    sample as f64 * 1000.0 / RATE as f64
}

#[derive(Clone)]
struct Word {
    text: String,
    key: String,
    sample: usize,
}

fn window_words(result: TimestampedResult, origin: usize, end: usize) -> Result<Vec<Word>> {
    let Some((text, _, times)) = owned_text(result, origin, origin, end)? else {
        return Ok(Vec::new());
    };
    let mut words = Vec::with_capacity(times.len());
    for (i, time) in times.iter().enumerate() {
        let next = times.get(i + 1).map_or(text.len(), |word| word.byte);
        let text = text[time.byte..next].trim();
        if !text.is_empty() {
            let key = text
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            // Keep equal timestamps (e.g. pieces emitted in the same frame).
            let sample = words
                .last()
                .map_or(time.sample, |w: &Word| w.sample.max(time.sample));
            words.push(Word {
                text: text.to_owned(),
                key,
                sample,
            });
        }
    }
    Ok(words)
}

fn emit(output: &mut Transcript, words: &[Word], end: usize) {
    let Some(first) = words.first() else { return };
    let mut text = String::new();
    let mut times = Vec::with_capacity(words.len());
    for word in words {
        if !text.is_empty() {
            text.push(' ');
        }
        times.push(WordTime {
            byte: text.len(),
            sample: word.sample,
        });
        text.push_str(&word.text);
    }
    // Diarization treats the end as exclusive. Equal starts across a splice
    // can overlap by one sample rather than moving either word's timestamp.
    let end = end.max(words[words.len() - 1].sample + 1);
    output.push((text, milliseconds(first.sample), milliseconds(end), times));
}

fn matches(a: &Word, b: &Word) -> bool {
    !a.key.is_empty() && a.key == b.key && a.sample.abs_diff(b.sample) <= MATCH_SLOP
}

fn nearby(words: &[Word], sample: usize) -> std::ops::Range<usize> {
    words.partition_point(|w| w.sample < sample.saturating_sub(MATCH_SLOP))
        ..words.partition_point(|w| w.sample <= sample + MATCH_SLOP)
}

fn unique(mut indices: impl Iterator<Item = usize>) -> Option<usize> {
    let index = indices.next()?;
    indices.next().is_none().then_some(index)
}

fn overlap_match(source: &[Word], i: usize, other: &[Word]) -> Option<usize> {
    let word = &source[i];
    let mut candidates = nearby(other, word.sample).filter(|&j| matches(word, &other[j]));
    let first = candidates.next()?;
    if candidates.next().is_none() {
        return Some(first);
    }
    // Adjacent words can distinguish repetitions that timestamps alone cannot.
    let previous = i
        .checked_sub(1)
        .and_then(|p| pair_match(&source[p..=i], other))
        .map(|p| p + 1);
    let next = source
        .get(i..i + 2)
        .and_then(|pair| pair_match(pair, other));
    match (previous, next) {
        (Some(a), Some(b)) if a != b => None,
        _ => previous.or(next),
    }
}

fn stitch<'a>(
    left: &'a [Word],
    right: &'a [Word],
    origin: usize,
    boundary: usize,
    end: usize,
) -> (usize, usize, Vec<&'a Word>, bool) {
    let owned_left = left.partition_point(|w| w.sample < boundary);
    let owned_right = right.partition_point(|w| w.sample < boundary);
    let first = left.partition_point(|w| w.sample < origin);
    let right_end = right.partition_point(|w| w.sample < end);
    let mut left_matches = vec![None; left.len()];
    let mut right_matches = vec![None; right_end];
    let mut ordered = true;
    let mut last = None;
    for i in first..left.len() {
        if let Some(j) = overlap_match(&left[first..], i - first, &right[..right_end]) {
            if overlap_match(&right[..right_end], j, &left[first..]) == Some(i - first) {
                ordered &= last.is_none_or(|prev| prev < j);
                last = Some(j);
                left_matches[i] = Some(j);
                right_matches[j] = Some(i);
            }
        }
    }
    let corroborated = |i: usize, j: usize| {
        // Require a distinct matched neighbor close in both decodes. Allow
        // one unmatched context word, but do not bridge intervening core speech.
        let offsets: [(isize, isize); 6] =
            [(-1, -1), (1, 1), (-2, -1), (2, 1), (-1, -2), (1, 2)];
        offsets.into_iter().any(|(di, dj)| {
            let (Some(a), Some(b)) = (i.checked_add_signed(di), j.checked_add_signed(dj)) else {
                return false;
            };
            if left_matches.get(a) != Some(&Some(b)) {
                return false;
            }
            // Compare intervals so a shared clock shift cancels out.
            let left_gap = left[a].sample.abs_diff(left[i].sample);
            let right_gap = right[b].sample.abs_diff(right[j].sample);
            let left_between = i.min(a) + 1;
            let right_between = j.min(b) + 1;
            left[a].key != left[i].key
                && left_gap.max(right_gap) <= MAX_CORROBORATION_GAP
                && left_gap.abs_diff(right_gap) <= MAX_CORROBORATION_DRIFT
                && (di.abs() == 1
                    || (left_between >= owned_left && left_matches[left_between].is_none()))
                && (dj.abs() == 1
                    || (right_between < owned_right && right_matches[right_between].is_none()))
        })
    };
    // Use a single ordered splice rather than interleaving contradictory decodes.
    // Each dropped core word needs a surviving counterpart. If both copies
    // are core-owned, their match also needs local corroboration.
    let (l, r) = if ordered {
        left_matches
            .iter()
            .enumerate()
            .filter_map(|(i, j)| {
                let j = (*j)?;
                let l = i + 1;
                let r = j + 1;
                let monotonic = right.get(r).is_none_or(|w| w.sample >= left[i].sample);
                let safe = monotonic
                    && (l..owned_left).all(|k| {
                        left_matches[k].is_some_and(|other| {
                            other >= r && (other < owned_right || corroborated(k, other))
                        })
                    })
                    && (owned_right..r).all(|k| {
                        right_matches[k].is_some_and(|other| {
                            other < l && (other >= owned_left || corroborated(other, k))
                        })
                    });
                if !safe {
                    return None;
                }
                let discarded = left_matches[l.max(owned_left)..]
                    .iter()
                    .filter(|j| j.is_none())
                    .count()
                    + right_matches[..r.min(owned_right)]
                        .iter()
                        .filter(|i| i.is_none())
                        .count();
                Some((l, r, (discarded, left[i].sample.abs_diff(boundary))))
            })
            .min_by_key(|&(_, _, score)| score)
            .map_or_else(
                || {
                    // A left-only core word can block every matched-pair cut.
                    // Keep the full left core and skip only a corroborated right prefix.
                    let skip = duplicate_core_prefix(
                        &left[first..],
                        owned_left - first,
                        &right[..right_end],
                        owned_right,
                    );
                    (owned_left, owned_right + skip)
                },
                |(l, r, _)| (l, r),
            )
    } else {
        (owned_left, owned_right)
    };
    let discarded_right = &right[..r.min(owned_right)];
    // An ambiguous alignment or a repeated word with a plausible left match
    // is not evidence of a sustained omission.
    let priority = discarded_right.windows(PRIORITY_RUN).any(|run| {
        run.iter().all(|word| {
            !word.key.is_empty()
                && !nearby(&left[first..], word.sample).any(|i| matches(word, &left[first + i]))
        })
    });
    let mut evidence: Vec<_> = (l.max(owned_left)..left.len())
        .filter(|&i| !ordered || left_matches[i].is_none_or(|j| j < r))
        .map(|i| &left[i])
        .chain(
            (0..r.min(owned_right))
                .filter(|&j| !ordered || right_matches[j].is_none_or(|i| i >= l))
                .map(|j| &right[j]),
        )
        .filter(|w| !w.key.is_empty())
        .collect();
    evidence.sort_by_key(|w| w.sample);
    (l, r, evidence, priority)
}

fn duplicate_core_prefix(
    left: &[Word],
    owned_left: usize,
    right: &[Word],
    owned_right: usize,
) -> usize {
    let mut previous = None;
    let mut count = 0;
    for (j, word) in right.iter().enumerate().skip(owned_right) {
        let Some(i) = unique(nearby(left, word.sample).filter(|&i| matches(word, &left[i]))) else {
            break;
        };
        // Require uniqueness without neighboring disambiguation here: the
        // removed prefix is entirely core-owned.
        if i >= owned_left
            || previous.is_some_and(|p| p + 1 != i)
            || unique(nearby(right, left[i].sample).filter(|&k| matches(&left[i], &right[k])))
                != Some(j)
        {
            break;
        }
        previous = Some(i);
        count += 1;
    }
    if count >= MIN_FALLBACK_PHRASE {
        count
    } else {
        0
    }
}

fn pair_match(pair: &[Word], words: &[Word]) -> Option<usize> {
    unique(nearby(words, pair[0].sample).filter(|&i| {
        words
            .get(i + 1)
            .is_some_and(|next| matches(&pair[0], &words[i]) && matches(&pair[1], next))
    }))
}

fn anchored_retry(
    left: &[Word],
    right: &[Word],
    retry: &[Word],
    evidence: &[&Word],
    lo: usize,
    hi: usize,
) -> Option<(usize, usize, std::ops::Range<usize>)> {
    let (l, a) = left.windows(2).enumerate().rev().find_map(|(i, pair)| {
        let j = pair_match(pair, retry)?;
        (pair[1].sample < lo && pair_match(&retry[j..j + 2], left) == Some(i))
            .then_some((i + 2, j + 2))
    })?;
    let (r, b) = right.windows(2).enumerate().find_map(|(i, pair)| {
        let j = pair_match(pair, retry)?;
        (pair[0].sample >= hi && pair_match(&retry[j..j + 2], right) == Some(i)).then_some((i, j))
    })?;
    let interior = retry.get(a..b)?;
    if interior.len() <= left.len() - l + r
        || interior.first()?.sample < left[l - 1].sample
        || interior.last()?.sample > right[r].sample
    {
        return None;
    }
    let retained: Vec<_> = left[l..].iter().chain(&right[..r]).collect();
    let anchors = left[l - 2..l].iter().chain(&right[r..r + 2]);
    let extra = interior.len() - retained.len();
    // The exception applies only to a word with no ordinary match anywhere in
    // the interior, not to reordered or ambiguously repeated speech.
    let missing = retained
        .iter()
        .position(|old| !nearby(interior, old.sample).any(|j| matches(old, &interior[j])));
    if missing.is_some() && (evidence.len() < STRONG_EVIDENCE || extra < MIN_ADDITIONAL_WORDS) {
        return None;
    }

    let mut cursor = 0;
    let mut evidence_cursor = 0;
    let mut corroborated = 0;
    let mut check_extra = |words: &[Word], substitute: Option<&Word>| {
        let mut covered = substitute.is_none();
        for word in words {
            // Do not introduce another nearby copy of an original word or anchor.
            if anchors
                .clone()
                .chain(retained.iter().copied())
                .any(|old| matches(old, word))
            {
                return None;
            }
            if let Some(old) = substitute {
                covered |= !word.key.is_empty()
                    && old.key != word.key
                    && old.sample.abs_diff(word.sample) <= RATE;
            }
            // Count one-to-one: two sightings of the same retry word are not two votes.
            if let Some(i) = evidence[evidence_cursor..]
                .iter()
                .position(|old| matches(old, word))
            {
                corroborated += 1;
                evidence_cursor += i + 1;
            }
        }
        covered.then_some(())
    };
    let mut substitute = None;
    for (i, &word) in retained.iter().enumerate() {
        if missing == Some(i) {
            substitute = Some(word);
            continue;
        }
        let advance = interior[cursor..].iter().position(|w| matches(word, w))?;
        check_extra(&interior[cursor..cursor + advance], substitute.take())?;
        cursor += advance + 1;
    }
    check_extra(&interior[cursor..], substitute)?;
    let required = if missing.is_some() {
        STRONG_EVIDENCE
    } else {
        1
    };
    (corroborated >= required).then_some((l, r, a..b))
}

pub(super) fn owned_text(
    result: TimestampedResult,
    origin: usize,
    start: usize,
    end: usize,
) -> Result<Option<(String, usize, Vec<WordTime>)>> {
    ensure!(
        result.tokens.len() == result.timestamps.len(),
        "Unmatched Parakeet token times"
    );
    let mut first = None;
    let mut word_is_owned = false;
    let mut text = String::new();
    let mut words = Vec::new();
    for (index, (token, seconds)) in result.tokens.iter().zip(result.timestamps).enumerate() {
        ensure!(
            seconds.is_finite() && seconds >= 0.0,
            "Invalid Parakeet token time"
        );
        if index == 0 || token.starts_with(' ') {
            let position = origin.saturating_add((seconds as f64 * RATE as f64).round() as usize);
            // Assign by the start of a word, keeping its punctuation and subword pieces together.
            word_is_owned = (start..end).contains(&position);
            if word_is_owned {
                first.get_or_insert(position);
                words.push((text.len(), position));
            }
        }
        if word_is_owned {
            text.push_str(token);
        }
    }
    let leading = text.len() - text.trim_start().len();
    let text = text.trim().to_owned();
    let words = words
        .into_iter()
        .filter_map(|(byte, sample)| {
            let byte = byte.saturating_sub(leading);
            (byte < text.len()).then_some(WordTime { byte, sample })
        })
        .collect();
    Ok(first
        .filter(|_| !text.is_empty())
        .map(|sample| (text, sample, words)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(words: &[(&str, f32)]) -> TimestampedResult {
        TimestampedResult {
            text: String::new(),
            tokens: words.iter().map(|(word, _)| format!(" {word}")).collect(),
            timestamps: words.iter().map(|(_, seconds)| *seconds).collect(),
        }
    }

    // Encode absolute sample indices to check even the PCM at shifted seams.
    fn run(
        total: usize,
        mut decode: impl FnMut(SavedWindow, usize, usize) -> Result<TimestampedResult>,
    ) -> Result<(Transcript, usize, usize)> {
        struct Stream<I>(I);
        impl<I: Iterator<Item = u8>> Read for Stream<I> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                Ok(buf
                    .iter_mut()
                    .zip(self.0.by_ref())
                    .map(|(dst, byte)| *dst = byte)
                    .count())
            }
        }
        let pcm = Stream((0..total).flat_map(|i| (i as f32).to_le_bytes()));
        let result = transcribe_pcm(pcm, 3 * RATE, &mut |samples, kind| {
            let start = samples[0] as usize;
            assert!(samples.len() <= 30 * RATE && start + samples.len() <= total);
            assert!(samples
                .iter()
                .enumerate()
                .all(|(i, s)| *s == (start + i) as f32));
            decode(kind, start, samples.len())
        })?;
        for (text, start_ms, end_ms, words) in &result.0 {
            // Match create_transcript_segments and diarization's valid_word_starts.
            let seconds = start_ms / 1000.0..end_ms / 1000.0;
            assert!(*end_ms <= milliseconds(total));
            assert!(
                words
                    .iter()
                    .all(|word| seconds.contains(&(word.sample as f64 / RATE as f64))),
                "word start outside {seconds:?} in {text:?}"
            );
        }
        Ok(result)
    }

    fn text(output: &Transcript) -> String {
        output
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn stitches_shifted_matches_and_preserves_a_neighbor_omission() {
        let (output, attempts, _) = run(41 * RATE, |kind, start, _| {
            assert!(matches!(kind, SavedWindow::Core));
            Ok(if start == 0 {
                reply(&[
                    ("before", 20.0),
                    ("common", 23.9),
                    ("omitted", 24.3),
                    ("tail", 24.7),
                ])
            } else {
                reply(&[("common.", 3.1), ("tail", 3.8), ("after", 5.0)])
            })
        })
        .unwrap();
        assert_eq!(text(&output), "before common omitted tail after");
        assert_eq!(attempts, 0);
    }

    #[test]
    fn keeps_both_core_occurrences_of_an_isolated_cross_core_match() {
        let mut cores = 0;
        let (output, attempted, accepted) = run(41 * RATE, |kind, start, len| {
            assert!(matches!(kind, SavedWindow::Core));
            cores += 1;
            Ok(match (start, len) {
                (0, len) if len == 27 * RATE => reply(&[("say", 23.50), ("yes", 23.88)]),
                (start, len) if (start, len) == (21 * RATE, 20 * RATE) => {
                    reply(&[("yes", 3.16), ("please", 3.55)])
                }
                _ => panic!("unexpected core range: {start} + {len}"),
            })
        })
        .unwrap();
        assert_eq!(text(&output), "say yes yes please");
        assert_eq!((cores, attempted, accepted), (2, 0, 0));
        assert!(output
            .iter()
            .flat_map(|row| row.3.iter().map(|word| word.sample))
            .eq([376_000, 382_080, 386_560, 392_800]));
    }

    #[test]
    fn shared_neighbor_requires_consistent_timing_to_deduplicate_core_words() {
        for (right_yes, expected) in [
            (3.16, "say yes yes please"), // 280 ms disagreement: two occurrences.
            (3.03, "say yes please"),     // 150 ms jitter: one occurrence.
        ] {
            let (output, attempted, accepted) = run(41 * RATE, |kind, start, len| {
                assert!(matches!(kind, SavedWindow::Core));
                Ok(if start == 0 {
                    assert_eq!(len, 27 * RATE);
                    reply(&[("say", 23.50), ("yes", 23.88)])
                } else {
                    assert_eq!((start, len), (21 * RATE, 20 * RATE));
                    reply(&[("say", 2.50), ("yes", right_yes), ("please", 3.55)])
                })
            })
            .unwrap();
            assert_eq!(text(&output), expected, "right yes at {right_yes}s");
            assert_eq!((attempted, accepted), (0, 0));
        }
    }

    #[test]
    fn unrelated_splice_anchors_cannot_drop_an_isolated_core_occurrence() {
        for (left, right, expected) in [
            (
                &[
                    ("say", 23.50),
                    ("yes", 23.88),
                    ("later", 24.67),
                    ("match", 24.88),
                ][..],
                &[
                    ("yes", 3.16),
                    ("please", 3.55),
                    ("later", 3.67),
                    ("match", 3.88),
                ][..],
                "say yes yes please later match",
            ),
            (
                &[("intro", 22.30), ("cue", 23.10), ("yes", 23.88)][..],
                &[("intro", 1.30), ("cue", 2.10), ("please", 3.01), ("yes", 3.16)][..],
                "intro cue yes please yes",
            ),
        ] {
            let (output, attempted, accepted) = run(41 * RATE, |kind, start, _| {
                assert!(matches!(kind, SavedWindow::Core));
                Ok(reply(if start == 0 { left } else { right }))
            })
            .unwrap();
            assert_eq!(text(&output), expected);
            assert_eq!((attempted, accepted), (0, 0));
        }
    }

    #[test]
    fn deduplicates_a_core_owned_phrase_without_dropping_the_left_only_word() {
        for (repeat_blue, expected) in [
            (false, "red green blue yellow purple"),
            (true, "red green blue yellow blue purple"),
        ] {
            let mut cores = 0;
            let (output, attempted, accepted) = run(41 * RATE, |kind, start, _| {
                assert!(matches!(kind, SavedWindow::Core));
                cores += 1;
                Ok(if start == 0 {
                    reply(&[
                        ("red", 23.64),
                        ("green", 23.73),
                        ("blue", 23.84),
                        ("yellow", 23.96),
                    ])
                } else {
                    assert_eq!(start, 21 * RATE);
                    let mut words = vec![("red", 3.01), ("green", 3.08), ("blue", 3.18)];
                    if repeat_blue {
                        words.push(("blue", 3.55));
                    }
                    words.push(("purple", 4.25));
                    reply(&words)
                })
            })
            .unwrap();
            assert_eq!((cores, attempted, accepted), (2, 0, 0));
            assert_eq!(text(&output), expected);
            let samples = output.iter().flat_map(|row| row.3.iter().map(|w| w.sample));
            assert!(samples.clone().zip(samples.skip(1)).all(|(a, b)| a <= b));
        }
    }

    #[test]
    fn keeps_both_core_copies_when_an_overlap_word_has_a_nearby_repeat() {
        let (output, attempts, _) = run(41 * RATE, |kind, start, _| {
            assert!(matches!(kind, SavedWindow::Core));
            Ok(if start == 0 {
                reply(&[
                    ("red", 23.64),
                    ("green", 23.73),
                    ("blue", 23.84),
                    ("yellow", 23.96),
                ])
            } else {
                reply(&[
                    ("red", 3.01),
                    ("green", 3.08),
                    ("blue", 3.18),
                    ("blue", 3.23),
                    ("purple", 4.25),
                ])
            })
        })
        .unwrap();
        assert_eq!(
            text(&output),
            "red green blue yellow red green blue blue purple"
        );
        assert_eq!(attempts, 0);
    }

    #[test]
    fn keeps_equal_word_starts_across_a_splice() {
        let (output, attempts, _) = run(29 * RATE, |kind, start, _| {
            assert!(matches!(kind, SavedWindow::Core));
            Ok(if start == 0 {
                reply(&[("common", 24.75)])
            } else {
                reply(&[("common", 3.75), ("after", 3.75)])
            })
        })
        .unwrap();
        assert_eq!(text(&output), "common after");
        assert_eq!(attempts, 0);
        assert_eq!(output.len(), 2);
        let shared_start = output[0].3.last().unwrap().sample;
        assert_eq!(shared_start, output[1].3[0].sample);
        assert_eq!(output[0].2, milliseconds(shared_start + 1));
    }

    #[test]
    fn keeps_right_lookback_words_when_the_left_window_omits_them() {
        let (output, attempts, _) = run(41 * RATE, |kind, start, _| {
            assert!(matches!(kind, SavedWindow::Core));
            Ok(if start == 0 {
                reply(&[("before", 20.0), ("common", 22.1), ("tail", 24.3)])
            } else {
                reply(&[
                    ("common", 1.2),
                    ("lookback", 2.7),
                    ("tail", 3.2),
                    ("after", 5.0),
                ])
            })
        })
        .unwrap();
        assert_eq!(text(&output), "before common lookback tail after");
        assert_eq!(attempts, 0);
    }

    #[test]
    fn clean_join_keeps_each_legitimate_repeat_and_valid_offsets() {
        let (output, attempts, _) = run(41 * RATE, |kind, start, _| {
            assert!(matches!(kind, SavedWindow::Core));
            Ok(if start == 0 {
                reply(&[
                    ("caf\u{e9}", 23.5),
                    ("yes", 23.85),
                    ("yes", 24.1),
                    ("go", 24.6),
                ])
            } else {
                reply(&[
                    ("Caf\u{e9},", 2.3),
                    ("yes", 2.65),
                    ("yes", 2.9),
                    ("go", 3.4),
                    ("\u{6771}\u{4eac}", 5.0),
                ])
            })
        })
        .unwrap();
        assert_eq!(text(&output), "caf\u{e9} yes yes go \u{6771}\u{4eac}");
        assert_eq!(attempts, 0);
        let mut last = 0;
        for (text, start, _, words) in &output {
            assert_eq!(*start, milliseconds(words[0].sample));
            assert!(words
                .iter()
                .map(|w| w.byte)
                .eq(std::iter::once(0).chain(text.match_indices(' ').map(|(i, _)| i + 1))));
            for word in words {
                assert!(text.is_char_boundary(word.byte));
                assert!(word.sample >= last);
                last = word.sample;
            }
        }
    }

    fn missed_paragraph(
        retry: Result<TimestampedResult>,
        total: usize,
    ) -> (Transcript, usize, usize) {
        let mut retry = Some(retry);
        run(total, |kind, start, len| match kind {
            SavedWindow::Core if start == 0 => {
                assert_eq!(len, 27 * RATE);
                Ok(reply(&[("opening", 17.0), ("anchor", 18.0)]))
            }
            SavedWindow::Core if start == 21 * RATE => Ok(reply(&[
                ("a", 2.0),
                ("suffix", 2.6),
                ("closing", 4.0),
                ("anchor", 5.0),
            ])),
            SavedWindow::Core => Ok(reply(&[])),
            SavedWindow::Shifted => {
                assert_eq!(start, 9 * RATE);
                assert_eq!(len, total.min(39 * RATE) - start);
                retry.take().unwrap()
            }
        })
        .unwrap()
    }

    #[test]
    fn shifted_window_recovers_full_passage_and_clips_to_eof() {
        for total in [28 * RATE, 41 * RATE] {
            let (output, attempted, accepted) = missed_paragraph(
                Ok(reply(&[
                    ("opening", 8.0),
                    ("anchor", 9.0),
                    ("a", 10.0),
                    ("whole", 11.0),
                    ("paragraph", 12.0),
                    ("with", 13.0),
                    ("a", 14.0),
                    ("suffix", 14.6),
                    ("closing", 16.0),
                    ("anchor", 17.0),
                ])),
                total,
            );
            assert_eq!((attempted, accepted), (1, 1));
            assert_eq!(
                text(&output),
                "opening anchor a whole paragraph with a suffix closing anchor"
            );
        }
    }

    #[test]
    fn rejects_failed_unanchored_or_unsupported_retries() {
        for retry in [
            Err(anyhow::anyhow!("synthetic decoder failure")),
            Ok(reply(&[
                ("opening", 8.0),
                ("anchor", 9.0),
                ("suffix", 14.6),
                ("closing", 16.0),
            ])),
            Ok(reply(&[
                ("opening", 8.0),
                ("anchor", 9.0),
                ("unsupported", 14.6),
                ("closing", 16.0),
                ("anchor", 17.0),
            ])),
        ] {
            let (output, attempted, accepted) = missed_paragraph(retry, 49 * RATE);
            assert_eq!((attempted, accepted), (1, 0));
            assert_eq!(text(&output), "opening anchor closing anchor");
        }
    }

    #[test]
    fn left_shift_recovers_a_corroborated_passage_with_one_timing_covered_substitution() {
        for variant in 0..7 {
            let mut shifts = 0;
            let (output, attempts, accepted) = run(41 * RATE, |kind, start, len| {
                Ok(match kind {
                    SavedWindow::Core if start == 0 => reply(&[
                        ("opening", 13.0),
                        ("anchor", if variant == 6 { 13.1 } else { 14.0 }),
                        ("retained", 16.0),
                        ("legacy", 19.0),
                    ]),
                    SavedWindow::Core => reply(&[
                        ("seen", 0.4),
                        ("in", 0.9),
                        ("the", 1.4),
                        ("lookback", 2.4),
                        ("closing", 4.0),
                        ("anchor", 5.0),
                    ]),
                    SavedWindow::Shifted => {
                        shifts += 1;
                        assert_eq!(len, 30 * RATE);
                        if shifts == 1 {
                            assert_eq!(start, 9 * RATE);
                            reply(&[])
                        } else {
                            assert_eq!(start, 6 * RATE);
                            let mut words = vec![
                                ("opening", 7.0),
                                ("anchor", 8.0),
                                ("retained", 10.0),
                                ("here", 11.0),
                                ("we", 11.4),
                                ("go", 11.6),
                                ("go", 11.9),
                                ("recovered", 13.76),
                                ("words", 14.9),
                                ("seen", 15.4),
                                ("in", 15.9),
                                ("the", 16.4),
                                ("lookback", 17.4),
                                ("closing", 19.0),
                                ("anchor", 20.0),
                            ];
                            match variant {
                                1 => words[7].1 = 14.1, // no candidate within one second
                                2 => words[9].0 = "not-corroborated",
                                3 => words[2].0 = "second-substitution",
                                4 => words.insert(3, ("retained", 10.2)),
                                5 => {
                                    words.drain(3..6);
                                } // insufficient net gain
                                6 => {
                                    words[1].1 = 7.1;
                                    words.splice(
                                        2..2,
                                        [("opening", 7.2), ("anchor", 7.3), ("gap", 9.0)],
                                    );
                                }
                                _ => {}
                            }
                            reply(&words)
                        }
                    }
                })
            })
            .unwrap();
            assert_eq!(attempts, 2, "variant {variant}");
            if variant == 0 {
                assert_eq!(accepted, 1);
                assert_eq!(text(&output), "opening anchor retained here we go go recovered words seen in the lookback closing anchor");
            } else {
                assert_eq!(accepted, 0, "variant {variant}");
                assert_eq!(
                    text(&output),
                    "opening anchor retained legacy closing anchor"
                );
            }
        }
    }

    #[test]
    fn sustained_omission_gets_one_retry_after_ordinary_quotas_are_spent() {
        let lookback = [
            "one", "two", "three", "four", "five", "six", "seven", "eight",
        ];
        let mut requests = Vec::new();
        let (output, attempted, accepted) = run(5 * CORE, |kind, start, len| {
            Ok(match kind {
                SavedWindow::Core => {
                    let join = (start + 3 * RATE) / CORE;
                    let mut words = vec![];
                    if join > 0 {
                        let count = match join {
                            1 | 2 => 4,
                            3 | 4 => 8,
                            _ => unreachable!(),
                        };
                        words.extend(
                            lookback[..count]
                                .iter()
                                .enumerate()
                                .map(|(i, &w)| (w, 0.25 + i as f32 * 0.3)),
                        );
                        words.extend([("closing", 4.0), ("anchor", 5.0)]);
                    }
                    let edge = if join == 0 { 0.0 } else { 3.0 };
                    words.extend([("opening", 14.0 + edge), ("anchor", 15.0 + edge)]);
                    reply(&words)
                }
                SavedWindow::Shifted => {
                    assert_eq!(len, 30 * RATE);
                    requests.push(start);
                    if start == 3 * CORE - LONG_LOOKBACK {
                        let mut words = vec![("opening", 8.0), ("anchor", 9.0), ("restored", 11.0)];
                        words.extend(
                            lookback
                                .iter()
                                .enumerate()
                                .map(|(i, &w)| (w, 15.25 + i as f32 * 0.3)),
                        );
                        words.extend([("closing", 19.0), ("anchor", 20.0)]);
                        reply(&words)
                    } else {
                        reply(&[])
                    }
                }
            })
        })
        .unwrap();
        assert_eq!(
            requests,
            [
                CORE - HALF_RETRY,
                CORE - LONG_LOOKBACK,
                2 * CORE - HALF_RETRY,
                3 * CORE - LONG_LOOKBACK
            ]
        );
        assert_eq!((attempted, accepted), (4, 1));
        assert_eq!(
            text(&output)
                .matches("restored one two three four five six seven eight closing anchor")
                .count(),
            1
        );
    }

    #[test]
    fn bounds_retries_on_a_long_recording_and_never_retries_the_start() {
        let mut primary = 0;
        let (_, attempted, accepted) = run(32 * CORE, |kind, start, len| match kind {
            SavedWindow::Core => {
                primary += 1;
                Ok(if start == 0 {
                    reply(&[("left", 17.0), ("anchor", 18.0)])
                } else {
                    reply(&[
                        ("discarded", 2.0),
                        ("right", 4.0),
                        ("anchor", 5.0),
                        ("left", 20.0),
                        ("anchor", 21.0),
                    ])
                })
            }
            SavedWindow::Shifted => {
                assert!(primary >= 2);
                assert_eq!((start + HALF_RETRY) % CORE, 0);
                assert_eq!(len, 30 * RATE);
                Ok(reply(&[]))
            }
        })
        .unwrap();
        assert_eq!(primary, 32);
        assert_eq!((attempted, accepted), (1 + 31 / 8, 0));
    }

    #[test]
    fn short_recording_needs_only_one_core_and_core_errors_are_fatal() {
        let (output, attempted, _) = run(RATE, |kind, start, len| {
            assert!(matches!(kind, SavedWindow::Core));
            assert_eq!((start, len), (0, RATE));
            Ok(reply(&[("short", 0.5)]))
        })
        .unwrap();
        assert_eq!(text(&output), "short");
        assert_eq!(attempted, 0);
        assert!(run(30 * RATE, |_, start, _| {
            ensure!(start == 0, "synthetic core failure");
            Ok(reply(&[("partial", 0.5)]))
        })
        .is_err());
    }

    fn result() -> TimestampedResult {
        TimestampedResult {
            text: String::new(),
            timestamps: vec![0.5, 0.75, 1.0, 1.25, 1.5],
            tokens: [" catch", "word", " next", "ly", "."]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    #[test]
    fn overlap_owns_each_word_once_without_splitting_subwords() {
        assert_eq!(
            owned_text(result(), RATE, RATE, RATE * 2).unwrap(),
            Some((
                "catchword".into(),
                RATE * 3 / 2,
                vec![WordTime {
                    byte: 0,
                    sample: RATE * 3 / 2
                }]
            ))
        );
        assert_eq!(
            owned_text(result(), RATE, RATE * 2, RATE * 3).unwrap(),
            Some((
                "nextly.".into(),
                RATE * 2,
                vec![WordTime {
                    byte: 0,
                    sample: RATE * 2
                }]
            ))
        );
    }
}
