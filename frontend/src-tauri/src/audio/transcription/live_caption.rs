use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::parakeet_engine::TimestampedResult;

pub(crate) const RATE: usize = 16_000;
pub(crate) const OVERLAP: usize = 2 * RATE;
pub(crate) const BRIEF_GAP: usize = RATE / 2;
const REVISABLE: usize = RATE * 5 / 4;
const JITTER: usize = RATE * 3 / 25;
const IDENTIFIER_JITTER: usize = RATE * 11 / 50;
const PHRASE_GAP: usize = RATE * 5 / 4;
const MAX_COMMITS: usize = 12;
const DRAFT_WINDOW: usize = 6 * RATE;
const DRAFT_REVISABLE: usize = RATE * 32 / 10;
const DRAFT_JITTER: usize = RATE * 16 / 100;
const DRAFT_CLEAR_GAP: usize = 3 * DRAFT_JITTER;
const DRAFT_SHIFT: usize = RATE * 4 / 5;
const DRAFT_STALL: usize = RATE * 9 / 5;
// The original draft was below the 24s forced-cut threshold, plus left context.
const MAX_COMMIT_RECOVERY: usize = 27 * RATE;

pub(crate) struct Window {
    pub samples: Vec<f32>,
    pub origin: usize,
    pub core: usize,
    pub epoch: u64,
    pub draft: bool,
}

impl Window {
    pub fn trim_draft(&mut self) -> bool {
        let skip = self.samples.len().saturating_sub(DRAFT_WINDOW);
        if !self.draft || skip == 0 {
            return false;
        }
        // The decoder starts later, but the segment identity (core) and end do not move.
        self.samples.drain(..skip);
        self.origin += skip;
        true
    }

    pub fn shifted_draft_pcm(&self) -> Option<(usize, Vec<f32>)> {
        (self.draft && self.samples.len() == DRAFT_WINDOW)
            .then(|| (self.origin + DRAFT_SHIFT, self.samples[DRAFT_SHIFT..].to_vec()))
    }
}

#[derive(Default)]
struct Pending {
    commits: VecDeque<Window>,
    draft: Option<Window>,
    draft_generation: u64,
    closed: bool,
    consumer_gone: bool,
    in_flight_commit: Option<usize>,
    rejected: u64,
}

impl Pending {
    fn discard_draft(&mut self) {
        self.draft = None;
        self.draft_generation += 1;
    }
}

#[derive(Default)]
pub(crate) struct Mailbox {
    pending: Mutex<Pending>,
    ready: Notify,
    space: Notify,
}

pub(crate) struct Producer(pub Arc<Mailbox>);
pub(crate) struct Consumer(pub Arc<Mailbox>);

impl Drop for Consumer {
    fn drop(&mut self) {
        let mut pending = self.0.pending.lock().unwrap();
        pending.consumer_gone = true;
        self.0.space.notify_one();
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        let mut pending = self.0.pending.lock().unwrap();
        pending.closed = true;
        pending.discard_draft();
        self.0.ready.notify_one();
    }
}

impl Producer {
    pub fn send(&self, window: Window) -> bool {
        let mut pending = self.0.pending.lock().unwrap();
        if pending.consumer_gone {
            return false;
        }
        if window.draft {
            pending.draft = Some(window);
        } else {
            pending.discard_draft();
            if pending.commits.len() == MAX_COMMITS {
                pending.rejected += 1;
                return false;
            }
            pending.commits.push_back(window);
        }
        self.0.ready.notify_one();
        true
    }

    // During shutdown capture has stopped. Wait for capacity without dropping the
    // last phrase or growing the queue. Consumer teardown wakes a waiting flush.
    pub async fn send_final(&self, window: Window) -> bool {
        debug_assert!(!window.draft);
        loop {
            {
                let mut pending = self.0.pending.lock().unwrap();
                if pending.consumer_gone {
                    return false;
                }
                pending.discard_draft();
                if pending.commits.len() < MAX_COMMITS {
                    pending.commits.push_back(window);
                    self.0.ready.notify_one();
                    return true;
                }
            }
            self.0.space.notified().await;
        }
    }

    pub fn discard_draft(&self) {
        self.0.pending.lock().unwrap().discard_draft();
    }
}

impl Mailbox {
    pub async fn next(&self) -> Option<(Window, u64)> {
        loop {
            {
                let mut pending = self.pending.lock().unwrap();
                pending.in_flight_commit = None;
                if let Some(window) = pending.commits.pop_front() {
                    pending.in_flight_commit = Some(window.core);
                    self.space.notify_one();
                    return Some((window, pending.draft_generation));
                }
                if let Some(window) = pending.draft.take() {
                    return Some((window, pending.draft_generation));
                }
                if pending.closed {
                    return None;
                }
            }
            self.ready.notified().await;
        }
    }

    pub fn draft_is_current(&self, generation: u64) -> bool {
        // New drafts still coalesce, but do not supersede an in-flight decode
        // of the same utterance. Commits and boundaries invalidate that decode.
        self.pending.lock().unwrap().draft_generation == generation
    }

    pub fn oldest_commit(&self) -> Option<usize> {
        let pending = self.pending.lock().unwrap();
        pending.in_flight_commit.or_else(|| pending.commits.front().map(|window| window.core))
    }

    pub fn rejected(&self) -> u64 {
        self.pending.lock().unwrap().rejected
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Word {
    pub text: String,
    pub at: usize,
    pub together: bool,
}

pub(crate) fn timed_words(result: &TimestampedResult, origin: usize, len: usize) -> Option<Vec<Word>> {
    if result.tokens.len() != result.timestamps.len()
        || result.timestamps.windows(2).any(|t| t[1] < t[0])
    {
        return None;
    }
    let mut words: Vec<Word> = Vec::new();
    let mut boundary = true;
    for (token, &time) in result.tokens.iter().zip(&result.timestamps) {
        let sample = (time as f64 * RATE as f64).round();
        if !time.is_finite() || time < 0.0 || sample >= len as f64 {
            return None;
        }
        for part in token.split_inclusive(char::is_whitespace) {
            let text = part.trim_end();
            if !text.is_empty() {
                if boundary || words.is_empty() {
                    let at = origin + sample as usize;
                    let together = words.last().is_some_and(|last| at - last.at <= PHRASE_GAP);
                    words.push(Word { text: text.into(), at, together });
                } else if let Some(word) = words.last_mut() {
                    word.text.push_str(text);
                }
            }
            boundary = part.ends_with(char::is_whitespace);
        }
    }
    words.iter().map(|word| word.text.as_str()).eq(result.text.split_whitespace()).then_some(words)
}

fn word_key(text: &str) -> String {
    text.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

#[derive(Default)]
pub(crate) struct Draft {
    core: Option<usize>,
    end: usize,
    words: Vec<Word>,
    last_word_timed: bool,
    stable: usize,
    complete: Option<Vec<Word>>,
    recovery: Option<(usize, usize, Vec<Word>)>, // origin, end, words of the last usable candidate
    last_crop: Option<(usize, usize, usize)>, // core, original origin, end
}

impl Draft {
    fn reset_for_core(&mut self, core: usize) {
        if self.core != Some(core) {
            *self = Self { core: Some(core), ..Self::default() };
        }
    }

    pub fn update_complete(&mut self, words: Option<Vec<Word>>, core: usize, end: usize, timed: bool) {
        self.reset_for_core(core);
        if let Some(words) = words {
            self.complete = Some(words.clone());
            self.words = words;
            self.last_word_timed = timed;
            self.end = end;
            self.recovery = None;
            self.stable = if timed { self.stable_prefix(end) } else { self.words.len() };
        }
    }

    pub fn can_retry_shifted(&self, core: usize, end: usize) -> bool {
        self.core == Some(core)
            && end > self.end && end - self.end <= 3 * RATE
            && matches!(self.words.as_slice(), [.., previous, last] if
                previous.at >= core && previous.at < last.at
                    && self.end.saturating_sub(last.at) <= DRAFT_STALL
                    && word_key(&previous.text) != word_key(&last.text))
    }

    pub fn needs_shifted_retry(&self, words: &[Word], end: usize) -> bool {
        let Some(old_end) = self.words.last().map(|word| word.at) else { return false; };
        let Some(new_end) = words.last().map(|word| word.at) else { return false; };
        new_end.saturating_add(DRAFT_JITTER) < old_end
            || (new_end <= old_end.saturating_add(DRAFT_JITTER) && end.saturating_sub(new_end) >= DRAFT_STALL)
    }

    pub fn extend_from_shifted(&mut self, words: Vec<Word>, origin: usize, end: usize) -> bool {
        let Some(i) = self.words.len().checked_sub(2) else { return false; };
        let old_last = &self.words[i + 1];
        // Require agreement on the final two visible words, not just on an earlier
        // overlap. The retry can append, but can never rewrite any visible text.
        let mut anchors = draft_anchors(&self.words, &words, i, origin, self.end);
        let (Some((a, j)), Some((b, k))) = (anchors.next(), anchors.next()) else { return false; };
        let Some(first) = words.get(k + 1) else { return false; };
        if a != i || b != i + 1 || k != j + 1
            || self.words[i].at >= old_last.at || words[j].at >= words[k].at
            || word_key(&self.words[i].text) == word_key(&old_last.text)
            || first.at <= old_last.at.saturating_add(DRAFT_JITTER)
            || (first.at <= words[k].at.saturating_add(2 * DRAFT_JITTER)
                && word_key(&first.text) == word_key(&old_last.text))
        {
            return false;
        }
        drop(anchors);
        self.words.extend(words.into_iter().skip(k + 1));
        self.last_word_timed = true;
        self.recovery = None;
        self.end = end;
        self.stable = self.stable.max(self.stable_prefix(end));
        true
    }

    fn backfill_onset(&mut self, next: &[Word], core: usize, origin: usize) {
        // Only a near-core crop can recover the opening. Never insert into a
        // settled prefix or take more than the one word adjacent to the anchor.
        if origin > core.saturating_add(DRAFT_JITTER) {
            return;
        }
        let i = self.words.partition_point(|word| word.at < core);
        if i < self.stable { return; }
        let mut anchors = draft_anchors(&self.words, next, i, origin, self.end);
        let (Some((a, j)), Some((b, k))) = (anchors.next(), anchors.next()) else { return; };
        if a != i || b != i + 1 || k != j + 1 || j != 1
            || self.words[a].at >= self.words[b].at || next[j].at >= next[k].at
            || word_key(&next[j].text) == word_key(&next[k].text)
        {
            return;
        }
        let first = &next[0];
        let key = word_key(&first.text);
        if first.at < core.max(origin.saturating_add(DRAFT_JITTER))
            || first.at.saturating_add(2 * DRAFT_JITTER) > self.words[a].at.min(next[j].at)
            || i.checked_sub(1).is_some_and(|p| self.words[p].at.saturating_add(DRAFT_JITTER) >= first.at)
            || key.chars().count() < 2 || !key.chars().all(char::is_alphabetic)
            || self.words.iter().any(|word| word_key(&word.text) == key)
        {
            return;
        }
        drop(anchors);
        self.words.insert(i, first.clone());
    }

    pub fn update_rolling(&mut self, tail: &Tail, words: Option<Vec<Word>>, core: usize, origin: usize, end: usize) {
        self.reset_for_core(core);
        let Some(words) = words else { return; };
        let Some(new_last) = words.last() else { return; };
        // A clipped hypothesis may share an anchor but end well before the last
        // visible word. That is not enough evidence to erase the visible suffix.
        let covers_visible_end = self.words.last().is_none_or(|last| {
            new_last.at.saturating_add(DRAFT_JITTER) >= last.at
        });
        let anchor = draft_anchors(&self.words, &words, self.stable, origin, self.end)
            .filter(|&(i, j)| covers_visible_end && words.get(j + 1).is_some_and(|after| after.at >= self.words[i].at))
            .last();
        if !self.words.iter().any(|word| word.at >= core) && origin <= core + DRAFT_JITTER {
            // Cropping silence/context at a new core is not an overlap failure.
            self.words = tail.revised(words, core, origin);
        } else if let Some((i, j)) = anchor {
            let preserves_visible = i + 1 == self.words.len();
            self.words.truncate(i + 1);
            // Backfill only when this splice kept every previously visible word.
            if preserves_visible {
                self.backfill_onset(&words, core, origin);
            }
            self.words.extend(words.into_iter().skip(j + 1));
        } else {
            let floor = self.recovery_floor(core, origin);
            let clear_suffix = self.words.last().and_then(|last| {
                if (last.at < core && !self.crop_is_past_stall(origin)) || origin > self.end {
                    return None;
                }
                let floor = (last.at + DRAFT_CLEAR_GAP).max(origin + DRAFT_JITTER).max(core);
                let j = words.partition_point(|word| word.at < floor);
                // The fresh phrase must also have a gap in this hypothesis. Do not
                // cut into continuous speech or duplicate a clipped identifier.
                let first = words.get(j)?;
                let previous = j.checked_sub(1).map(|i| &words[i]);
                if previous.is_some_and(|word| word.at.abs_diff(last.at) <= DRAFT_JITTER
                    && word_key(&word.text) != word_key(&last.text)) {
                    return None;
                }
                if last.at < core {
                    // With only context on screen, one crop needs more than an isolated word.
                    let key = word_key(&first.text);
                    if key.chars().count() < 2 || !key.chars().all(char::is_alphabetic)
                        || !words.get(j + 1).is_some_and(|second| {
                            let second_key = word_key(&second.text);
                            first.at < second.at && !second_key.is_empty() && key != second_key
                        })
                    {
                        return None;
                    }
                }
                (first.at - previous.map_or(last.at, |word| word.at) >= DRAFT_CLEAR_GAP).then_some(j)
            });
            let resume = clear_suffix.or_else(|| self.recovery.as_ref().and_then(|(previous_origin, previous_end, previous)| {
                let previous_floor = self.recovery_floor(core, *previous_origin);
                recovery_anchor(previous, &words, origin, *previous_end, previous_floor, floor)
            }));
            if let Some(j) = resume {
                // Do not pretend to resolve the join: show the fresh speech separately.
                if self.words.is_empty() {
                    self.words.clone_from(&tail.words);
                }
                self.stable = self.words.len();
                let mut suffix: Vec<_> = words.into_iter().skip(j).collect();
                suffix[0].together = false;
                self.words.extend(suffix);
            } else {
                if new_last.at >= floor {
                    // Retain earlier words for the uniqueness check, even though they cannot anchor.
                    self.recovery = Some((origin, end, words));
                }
                return;
            }
        }
        self.last_word_timed = true;
        self.recovery = None;
        self.end = end;
        self.stable = self.stable.max(self.stable_prefix(end));
    }

    fn crop_is_past_stall(&self, origin: usize) -> bool {
        self.last_word_timed && self.words.last().is_some_and(|last| {
            self.end.min(origin).saturating_sub(last.at) >= DRAFT_STALL
        })
    }

    fn recovery_floor(&self, core: usize, origin: usize) -> usize {
        // The accepted window may end well after its last visible word. Once a
        // crop is beyond that stalled speech, use the crop's safe interior.
        let seam = if self.crop_is_past_stall(origin) { core } else { self.end.max(core) };
        seam.max(origin).saturating_add(DRAFT_JITTER)
    }

    pub fn note_crop(&mut self, core: usize, original_origin: usize, end: usize) {
        self.reset_for_core(core);
        self.last_crop = Some((core, original_origin, end));
    }

    pub fn commit_recovery_len(&self, window: &Window) -> Option<usize> {
        let (core, origin, end) = self.last_crop?;
        if window.draft || (window.core, window.origin) != (core, origin) {
            return None;
        }
        let len = end.checked_sub(origin)?;
        (len > DRAFT_WINDOW && len <= MAX_COMMIT_RECOVERY && len < window.samples.len()).then_some(len)
    }

    fn stable_prefix(&self, end: usize) -> usize {
        self.words.partition_point(|word| word.at < end.saturating_sub(DRAFT_REVISABLE))
    }

    pub fn displayed<'a>(&'a self, tail: &'a Tail) -> &'a [Word] {
        if self.words.is_empty() { &tail.words } else { &self.words }
    }

    pub fn commit_revision(&mut self, words: Option<Vec<Word>>, core: usize, tail: &Tail) -> Option<Vec<Word>> {
        let draft = std::mem::take(self);
        // Only a complete, untrimmed hypothesis can rescue a failed commit.
        match words {
            Some(words) if words.len() > tail.words.len() => Some(words),
            words => draft.complete.filter(|_| draft.core == Some(core)).or(words),
        }
    }
}

fn recovery_anchor(previous: &[Word], next: &[Word], origin: usize, previous_end: usize, previous_floor: usize, floor: usize) -> Option<usize> {
    let mut last = None::<(usize, usize)>;
    draft_anchors(previous, next, 0, origin, previous_end)
        .filter(|&(i, j)| previous[i].at >= previous_floor && next[j].at >= floor)
        .find_map(|(i, j)| {
            let (a, b) = last.replace((i, j))?;
            (i == a + 1 && j == b + 1
                && previous[a].at < previous[i].at && next[b].at < next[j].at
                && word_key(&next[b].text) != word_key(&next[j].text)).then_some(b)
        })
}

fn draft_anchors<'a>(
    previous: &'a [Word], next: &'a [Word], stable: usize, origin: usize, previous_end: usize,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let old_keys: Vec<_> = previous.iter().map(|word| word_key(&word.text)).collect();
    let new_keys: Vec<_> = next.iter().map(|word| word_key(&word.text)).collect();
    // A word close to the cropped edge may be only the end of an identifier.
    previous.iter().enumerate().skip(stable).filter_map(move |(i, old)| {
        let key = &old_keys[i];
        if key.is_empty() || old.at < origin || old.at >= previous_end {
            return None;
        }
        let mut matches = next.iter().enumerate().filter(|&(j, new)| {
            new.at < previous_end && old.at.abs_diff(new.at) <= DRAFT_JITTER && &new_keys[j] == key
        });
        let (j, new) = matches.next()?;
        if new.at < origin + DRAFT_JITTER
            || matches.next().is_some()
            || previous.iter().enumerate().any(|(k, other)| {
                k != i && new.at.abs_diff(other.at) <= DRAFT_JITTER && &old_keys[k] == key
            })
        {
            return None;
        }
        Some((i, j))
    })
}

fn extends_identifier(old: &[Word], first: &str, candidate: &str) -> bool {
    let letters = first.bytes().take_while(u8::is_ascii_alphabetic).count();
    if !(1..=4).contains(&letters) || old.len() > 5 || !candidate.starts_with(first)
        || !candidate[letters..].bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let mut prefix = first.to_owned();
    for word in &old[1..] {
        let key = word_key(&word.text);
        let digit = match key.as_str() {
            "zero" => "0", "one" => "1", "two" => "2", "three" => "3", "four" => "4",
            "five" => "5", "six" => "6", "seven" => "7", "eight" => "8", "nine" => "9",
            digits if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) => digits,
            _ => return false,
        };
        prefix.push_str(digit);
    }
    candidate != first && candidate.starts_with(&prefix)
}

#[derive(Default)]
pub(crate) struct Tail {
    pub words: Vec<Word>,
    end: usize,
    last_settled: Option<Word>,
}

impl Tail {
    /// Keep the old tail unless a same-word, same-time anchor positively identifies
    /// shared speech. A tie is ambiguous (notably for rapid repeated words).
    pub fn revised(&self, mut next: Vec<Word>, core: usize, origin: usize) -> Vec<Word> {
        let mut old = self.words.clone();
        let seam = self.end.max(core);
        let anchor = old.iter().enumerate().rev().find_map(|(i, a)| {
            if a.at < origin || a.at >= self.end { return None; }
            let key_a = word_key(&a.text);
            let mut candidates = next.iter().enumerate().filter_map(|(j, b)| {
                if b.at >= seam || key_a.is_empty() { return None; }
                let key_b = word_key(&b.text);
                let tolerance = if key_a == key_b { JITTER }
                    else if extends_identifier(&old[i..], &key_a, &key_b) { IDENTIFIER_JITTER }
                    else { return None; };
                (a.at.abs_diff(b.at) <= tolerance).then_some((j, b, tolerance))
            });
            let (j, b, tolerance) = candidates.next()?;
            if candidates.next().is_some() || old.iter().enumerate().any(|(k, other)| {
                k != i && b.at.abs_diff(other.at) <= tolerance && word_key(&other.text) == key_a
            }) { return None; }
            Some((i, j))
        });
        if let Some((i, j)) = anchor {
            next[j].at = old[i].at.min(next.get(j + 1).map_or(usize::MAX, |word| word.at))
                .max(i.checked_sub(1).and_then(|i| old.get(i)).or(self.last_settled.as_ref()).map_or(0, |word| word.at));
            next[j].together = old[i].together;
            old.truncate(i);
            old.extend(next.drain(j..));
        } else {
            let previous = old.last().or(self.last_settled.as_ref());
            // Rescue a start just before a cut only if it is clearly newer
            // than everything the left window already recognized.
            let earliest = if origin < core && core == self.end {
                seam.saturating_sub(JITTER).max(previous.map_or(0, |word| word.at + JITTER))
            } else { seam };
            next.retain(|word| word.at >= earliest);
            if let Some(first) = next.first_mut() {
                // With no overlap anchor, only bridge a short, unfinished, timed phrase.
                first.together = previous.is_some_and(|last| {
                    first.at.saturating_sub(last.at) <= PHRASE_GAP &&
                        !last.text.ends_with(['.', '!', '?'])
                });
            }
            old.extend(next);
        }
        old
    }

    pub fn commit(&mut self, revision: Vec<Word>, end: usize) -> Vec<Word> {
        let mut revision = revision;
        let split = revision.partition_point(|word| word.at < end.saturating_sub(REVISABLE));
        self.words = revision.split_off(split);
        self.end = end;
        if let Some(word) = revision.last() { self.last_settled = Some(word.clone()); }
        revision
    }
}

#[derive(Default)]
pub(crate) struct Delay {
    since: Option<Instant>,
    shown: bool,
}

impl Delay {
    pub fn update(
        &mut self,
        now: Instant,
        lag: Option<usize>,
        healthy: bool,
        speaking: bool,
    ) -> bool {
        if !healthy || lag.is_none_or(|lag| lag < if self.shown { RATE } else { 4 * RATE }) {
            self.since = None;
            self.shown = false;
        } else {
            let since = *self.since.get_or_insert(now);
            self.shown = now.duration_since(since) >= Duration::from_secs(2);
        }
        self.shown && speaking
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, at: usize) -> Word {
        Word { text: text.into(), at, together: true }
    }

    #[test]
    fn only_draft_pcm_is_cropped_and_the_end_and_core_are_unchanged() {
        let len = 8 * RATE;
        let origin = RATE;
        let core = 2 * RATE;
        let samples: Vec<_> = (0..len).map(|i| i as f32).collect();
        let mut draft = Window { samples: samples.clone(), origin, core, epoch: 7, draft: true };
        assert!(draft.trim_draft());
        assert_eq!(draft.samples, samples[len - DRAFT_WINDOW..]);
        assert_eq!(draft.origin + draft.samples.len(), origin + len);
        assert!(draft.origin > draft.core);
        assert_eq!((draft.core, draft.epoch), (core, 7));
        assert!(!draft.trim_draft());

        let mut commit = Window { samples: samples.clone(), origin, core, epoch: 7, draft: false };
        assert!(!commit.trim_draft());
        assert_eq!((commit.samples, commit.origin, commit.core), (samples, origin, core));
    }

    fn at_ms(text: &str, ms: usize) -> Word { word(text, ms * 16) }

    fn texts(words: &[Word]) -> Vec<&str> {
        words.iter().map(|word| word.text.as_str()).collect()
    }

    #[test]
    fn rolling_draft_preserves_prefix_and_revises_only_after_timed_anchor() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        draft.update_complete(Some(vec![
            at_ms("old", 900), at_ms("anchor", 3400), at_ms("K", 4300), at_ms("seven", 4600),
        ]), 0, 6 * RATE, true);
        draft.update_rolling(&tail, Some(vec![
            at_ms("noise", 2400), at_ms("Anchor,", 3500), at_ms("K76", 4350), at_ms("confirmed", 7000),
        ]), 0, 2400 * 16, 8400 * 16);
        let words = draft.displayed(&tail);
        assert_eq!(texts(words), ["old", "anchor", "K76", "confirmed"]);
        assert_eq!(words[1].at, 3400 * 16);
        assert_eq!(draft.stable, 3);

        // The identifier is now stable. It must not anchor a replacement of
        // "confirmed"; independently separated speech can still follow it.
        draft.update_rolling(&tail, Some(vec![at_ms("K76", 4350), at_ms("later", 9600)]),
            0, 4000 * 16, 10 * RATE);
        assert_eq!(texts(draft.displayed(&tail)), ["old", "anchor", "K76", "confirmed", "later"]);
        let fallback = draft.commit_revision(None, 0, &tail).unwrap();
        assert_eq!(texts(&fallback), ["old", "anchor", "K", "seven"]);
        assert!(draft.displayed(&tail).is_empty());
    }

    #[test]
    fn rolling_draft_holds_ambiguous_repeat_partial_identifier_and_untimed_results() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        draft.update_complete(Some(vec![
            at_ms("prefix", 1000), at_ms("yes", 3900), at_ms("yes", 4070), at_ms("B", 5300),
        ]), 0, 6 * RATE, true);
        for (origin, words) in [
            (2400, Some(vec![at_ms("yes", 3980), at_ms("B42", 5320), at_ms("next", 7000)])),
            (5200, Some(vec![at_ms("B", 5310), at_ms("42", 5460), at_ms("next", 8000)])),
            (7600, None),
        ] {
            draft.update_rolling(&tail, words, 0, origin * 16, (origin + 6000) * 16);
            assert_eq!(texts(draft.displayed(&tail)), ["prefix", "yes", "yes", "B"]);
            assert_eq!(draft.end, 6 * RATE);
        }
    }

    #[test]
    fn a_cropped_first_draft_cannot_replace_an_unseen_segment_and_new_core_resets_it() {
        let tail = Tail { words: vec![at_ms("previous", 900)], ..Tail::default() };
        let mut draft = Draft::default();
        draft.update_rolling(&tail, Some(vec![at_ms("late", 5000)]), RATE, 4 * RATE, 10 * RATE);
        assert_eq!(texts(draft.displayed(&tail)), ["previous"]);
        draft.update_complete(Some(vec![at_ms("previous", 900), at_ms("new", 10500)]), 10 * RATE, 12 * RATE, true);
        assert_eq!(texts(&draft.commit_revision(None, 10 * RATE, &tail).unwrap()), ["previous", "new"]);
        assert_eq!(texts(draft.displayed(&tail)), ["previous"]);
    }

    #[test]
    fn a_crop_near_the_new_core_can_start_after_silent_short_drafts() {
        let tail = Tail { words: vec![at_ms("Finished.", 20_960)], end: 22_150 * 16, ..Tail::default() };
        let core = tail.end;
        let mut draft = Draft::default();
        draft.update_complete(Some(tail.words.clone()), core, 25_800 * 16, true);
        draft.update_rolling(&tail, Some(vec![at_ms("Next", 22_300), at_ms("on", 22_540), at_ms("the", 22_800)]),
            core, 22_200 * 16, 28_200 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["Finished.", "Next", "on", "the"]);
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), ["Finished."]);
    }

    #[test]
    fn a_clear_gap_can_show_the_next_phrase_without_waiting_for_another_decode() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        let core = 80 * RATE;
        draft.update_complete(Some(vec![at_ms("nearly", 90_320)]), core, 91_200 * 16, true);
        draft.update_rolling(&tail, Some(vec![
            at_ms("nearly", 90_580), at_ms("done.", 91_370), at_ms("Next", 92_090), at_ms("item", 92_410),
        ]), core, 87_600 * 16, 93_600 * 16);
        let visible = draft.displayed(&tail);
        assert_eq!(texts(visible), ["nearly", "done.", "Next", "item"]);
        assert!(!visible[1].together); // A different clock offset is not a reliable splice.
    }

    #[test]
    fn rolling_draft_resumes_after_a_stalled_context_only_display() {
        // Rebased IB4002 window/word clocks, with substitute text. The last
        // short decode showed only pre-core context; the first crop didn't advance it.
        let core = 3_800 * 16;
        let prior = at_ms("Earlier.", 2_990);
        let tail = Tail { words: vec![prior.clone()], ..Tail::default() };
        let mut draft = Draft::default();
        draft.update_complete(Some(tail.words.clone()), core, 7_400 * 16, true);
        draft.update_rolling(&tail, Some(vec![]), core, 3_800 * 16, 9_800 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["Earlier."]);
        assert!(!draft.can_retry_shifted(core, 12_200 * 16));

        draft.update_rolling(&tail, Some(vec![at_ms("new", 6_550), at_ms("speech", 7_030),
            at_ms("continues", 7_190)]), core, 6_200 * 16, 12_200 * 16);

        let visible = draft.displayed(&tail);
        assert_eq!(texts(visible), ["Earlier.", "new", "speech", "continues"]);
        assert_eq!((visible[0].at, visible[0].together), (prior.at, prior.together));
        assert!(!visible[1].together);
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), ["Earlier."]);
    }

    #[test]
    fn a_stalled_context_only_display_holds_unconfirmed_or_clipped_speech() {
        let core = 3_800 * 16;
        let tail = Tail { words: vec![at_ms("Earlier.", 2_990)], ..Tail::default() };
        for (timed, words) in [
            (true, None),
            (true, Some(vec![at_ms("alone", 6_550)])),
            (true, Some(vec![at_ms("again", 6_550), at_ms("again", 7_030)])),
            (true, Some(vec![at_ms("42", 6_550), at_ms("next", 7_030)])),
            // Mixed speech at the left edge leaves no reliable break before the pair.
            (true, Some(vec![at_ms("K", 6_200), at_ms("seven", 6_550), at_ms("next", 7_030)])),
            (false, Some(vec![at_ms("new", 6_550), at_ms("speech", 7_030)])),
        ] {
            let mut draft = Draft::default();
            draft.update_complete(Some(tail.words.clone()), core, 7_400 * 16, timed);
            draft.update_rolling(&tail, words, core, 6_200 * 16, 12_200 * 16);
            assert_eq!(texts(draft.displayed(&tail)), ["Earlier."]);
            assert_eq!(draft.end, 7_400 * 16);
        }
    }

    #[test]
    fn corroborated_speech_does_not_have_to_start_after_the_stalled_audio_endpoint() {
        let tail = Tail::default();
        let core = RATE;
        let mut draft = Draft::default();
        draft.update_complete(Some(vec![at_ms("Earlier.", 4_000)]), core, 12 * RATE, true);
        draft.update_rolling(&tail, Some(vec![at_ms("edge", 8_400), at_ms("noise", 8_640),
            at_ms("new", 11_040), at_ms("speech", 11_440)]), core, 8_400 * 16, 14_400 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["Earlier."]);

        draft.update_rolling(&tail, Some(vec![at_ms("clipped", 10_800),
            at_ms("New", 11_080), at_ms("speech", 11_480), at_ms("continues", 12_800)]),
            core, 10_800 * 16, 16_800 * 16);
        let visible = draft.displayed(&tail);
        assert_eq!(texts(visible), ["Earlier.", "New", "speech", "continues"]);
        assert!(!visible[1].together);
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), ["Earlier."]);
    }

    #[test]
    fn rightmost_reliable_anchor_does_not_drop_an_existing_overlap_phrase() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        draft.update_complete(Some(vec![at_ms("it", 4200), at_ms("yeah", 4600), at_ms("have", 4950), at_ms("actually", 5200)]),
            0, 6 * RATE, true);
        draft.update_rolling(&tail, Some(vec![at_ms("it", 4220), at_ms("actually", 5280), at_ms("there", 6500)]),
            0, 2400 * 16, 8400 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["it", "yeah", "have", "actually", "there"]);
    }

    #[test]
    fn near_core_crop_backfills_one_timed_onset_without_replacing_visible_words() {
        let core = 22_810 * 16;
        let tail = Tail::default();
        let prior = vec![at_ms("check", 23_930), at_ms("the", 24_090),
            at_ms("render", 24_410), at_ms("settings", 24_730)];
        let mut draft = Draft::default();
        draft.update_complete(Some(prior.clone()), core, 26_400 * 16, true);
        draft.update_rolling(&tail, Some(vec![at_ms("Display?", 23_040), at_ms("Check", 23_920),
            at_ms("the", 24_080), at_ms("render", 24_480), at_ms("settings", 24_720),
            at_ms("first.", 25_200)]), core, 22_800 * 16, 28_800 * 16);

        let visible = draft.displayed(&tail);
        assert_eq!(texts(visible), ["Display?", "check", "the", "render", "settings", "first."]);
        assert_eq!(visible[0].at, 23_040 * 16);
        assert!(visible[1..].iter().zip(&prior).all(|(a, b)| a.at == b.at && a.together == b.together));
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), texts(&prior));
    }

    #[test]
    fn onset_backfill_rejects_clipped_repeated_or_weakly_anchored_words() {
        let core = 22_810 * 16;
        let tail = Tail::default();
        for (opening, at, second, duplicate) in [
            ("Display", 22_900, "the", false),
            ("Display", 22_750, "the", false),
            ("Display", 23_750, "the", false),
            ("Display", 23_040, "your", false),
            ("Display", 23_040, "the", true),
            ("render", 23_040, "the", false),
            ("K42", 23_040, "the", false),
        ] {
            let mut draft = Draft::default();
            draft.update_complete(Some(vec![at_ms("check", 23_930), at_ms("the", 24_090),
                at_ms("render", 24_410)]), core, 26_400 * 16, true);
            let mut next = vec![at_ms(opening, at), at_ms("check", 23_920)];
            if duplicate { next.push(at_ms("check", 24_000)); }
            next.extend([at_ms(second, 24_080), at_ms("render", 24_480), at_ms("first.", 25_200)]);
            draft.update_rolling(&tail, Some(next), core, 22_800 * 16, 28_800 * 16);
            assert_eq!(texts(draft.displayed(&tail)), ["check", "the", "render", "first."]);
        }
    }

    #[test]
    fn anchored_crop_ending_early_cannot_roll_back_the_visible_tail() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        let core = 22_810 * 16;
        draft.update_complete(Some(vec![at_ms("shared", 26_800), at_ms("first", 27_360),
            at_ms("second", 27_760), at_ms("third", 28_320)]), core, 28_800 * 16, true);
        draft.update_rolling(&tail, Some(vec![at_ms("shared", 26_880), at_ms("different", 27_120)]),
            core, 25_200 * 16, 31_200 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["shared", "first", "second", "third"]);
        assert_eq!(draft.end, 28_800 * 16);

        // A usable next crop still revises the tail, even if its timestamps drift slightly.
        draft.update_rolling(&tail, Some(vec![at_ms("second", 27_840), at_ms("revised", 28_240)]),
            core, 27_600 * 16, 33_600 * 16);
        assert_eq!(texts(draft.displayed(&tail)), ["shared", "first", "second", "revised"]);
        assert_eq!(draft.end, 33_600 * 16);
    }

    #[test]
    fn shifted_draft_uses_only_the_last_5_2_seconds_and_keeps_the_endpoint() {
        let samples: Vec<_> = (0..DRAFT_WINDOW).map(|i| i as f32).collect();
        let mut window = Window { samples, origin: 25_200 * 16, core: 22_810 * 16, epoch: 0, draft: true };
        let (origin, shifted) = window.shifted_draft_pcm().unwrap();
        assert_eq!(origin, 26 * RATE);
        assert_eq!(shifted, window.samples[DRAFT_SHIFT..]);
        assert_eq!(shifted.len(), 83_200);
        assert_eq!(origin + shifted.len(), 31_200 * 16);
        window.draft = false;
        assert!(window.shifted_draft_pcm().is_none());
        window.draft = true;
        window.samples.pop();
        assert!(window.shifted_draft_pcm().is_none());
    }

    #[test]
    fn shifted_recovery_requires_a_recent_stall_then_a_unique_terminal_pair() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        let core = 22_810 * 16;
        let end = 31_200 * 16;
        let origin = 26 * RATE;
        let original = vec![at_ms("Earlier", 27_360), at_ms("review", 28_000), at_ms("today", 28_320)];
        draft.update_complete(Some(original.clone()), core, 28_800 * 16, true);
        assert!(draft.can_retry_shifted(core, end));
        assert!(!draft.can_retry_shifted(core + 1, end));
        assert!(!draft.can_retry_shifted(core, 33_600 * 16));
        assert!(draft.needs_shifted_retry(&[at_ms("earlier", 27_120)], end));
        assert!(draft.needs_shifted_retry(&[at_ms("today", 28_400)], end));
        assert!(!draft.needs_shifted_retry(&[], end));
        assert!(!draft.needs_shifted_retry(&[at_ms("new", 30_560)], end));

        for hypothesis in [
            vec![at_ms("review", 28_080), at_ms("Today,", 28_480)],
            vec![at_ms("review", 28_080), at_ms("today", 28_240), at_ms("today", 28_480), at_ms("next", 28_880)],
            vec![at_ms("review", 28_080), at_ms("today", 28_480), at_ms("today", 28_640), at_ms("next", 28_880)],
            vec![at_ms("review", 28_080), at_ms("different", 28_480), at_ms("next", 28_880)],
        ] {
            assert!(!draft.extend_from_shifted(hypothesis, origin, end));
            assert_eq!(texts(draft.displayed(&tail)), ["Earlier", "review", "today"]);
            assert_eq!(draft.end, 28_800 * 16);
        }
        assert!(draft.extend_from_shifted(vec![at_ms("review", 28_080), at_ms("Today,", 28_480),
            at_ms("next", 28_880), at_ms("topic", 30_560)], origin, end));
        let shown = draft.displayed(&tail);
        assert_eq!(texts(shown), ["Earlier", "review", "today", "next", "topic"]);
        assert!(original.iter().zip(shown).all(|(a, b)| a.at == b.at && a.together == b.together));
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), ["Earlier", "review", "today"]);
    }

    #[test]
    fn commit_recovery_uses_a_bounded_prefix_of_only_the_matching_full_window() {
        let mut draft = Draft::default();
        let origin = 66_290 * 16;
        let core = 68_520 * 16;
        let end = 79_800 * 16;
        draft.note_crop(core, origin, end);
        let mut commit = Window { samples: vec![0.; 80_620 * 16 - origin], origin, core, epoch: 0, draft: false };
        assert_eq!(draft.commit_recovery_len(&commit), Some(end - origin));
        commit.origin += 16;
        assert!(draft.commit_recovery_len(&commit).is_none());
        commit.origin = origin;
        commit.samples.truncate(end - origin - 1);
        assert!(draft.commit_recovery_len(&commit).is_none());
        commit.samples.resize(28 * RATE, 0.0);
        draft.note_crop(core, origin, origin + 28 * RATE);
        assert!(draft.commit_recovery_len(&commit).is_none());
    }

    #[test]
    fn rolling_draft_resumes_after_skipped_windows_and_repeated_overlap_failures() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        let core = RATE;
        draft.update_complete(Some(vec![at_ms("steady", 5000)]), core, 6 * RATE, true);
        // The next available window no longer overlaps the displayed one.
        for (end_ms, words) in [
            (14_400, Some(vec![at_ms("again", 11_100), at_ms("again", 11_220)])),
            (16_800, None),
            (19_200, Some(vec![at_ms("new", 16_000), at_ms("phrase", 16_480)])),
        ] {
            draft.update_rolling(&tail, words, core, (end_ms - 6000) * 16, end_ms * 16);
            assert_eq!(texts(draft.displayed(&tail)), ["steady"]);
        }
        draft.update_rolling(&tail, Some(vec![
            at_ms("unconfirmed", 15_900), at_ms("New,", 16_080), at_ms("phrase", 16_560), at_ms("continues", 20_000),
        ]), core, 15_600 * 16, 21_600 * 16);
        let visible = draft.displayed(&tail);
        assert_eq!(texts(visible), ["steady", "New,", "phrase", "continues"]);
        assert!(!visible[1].together);
        assert_eq!(visible[0].at, 5000 * 16);

        let full_commit = vec![at_ms("authoritative", 2000), at_ms("commit", 21_100)];
        assert_eq!(texts(&draft.commit_revision(Some(full_commit), core, &tail).unwrap()), ["authoritative", "commit"]);
        assert!(draft.displayed(&tail).is_empty());
        assert!(draft.commit_revision(None, core, &tail).is_none());
    }

    #[test]
    fn empty_complete_draft_replaces_the_previous_fallback() {
        let mut tail = Tail::default();
        let mut draft = Draft::default();
        let core = 0;
        draft.update_complete(Some(vec![at_ms("old", 600)]), core, 1_200 * 16, true);
        assert_eq!(texts(draft.displayed(&tail)), ["old"]);
        draft.update_complete(Some(Vec::new()), core, 3_600 * 16, true);
        assert!(draft.displayed(&tail).is_empty());

        let revision = draft.commit_revision(Some(Vec::new()), core, &tail).unwrap();
        assert!(tail.commit(revision, 4 * RATE).is_empty());
        assert!(tail.words.is_empty());
    }

    #[test]
    fn untimed_complete_draft_displays_and_can_rescue_only_its_own_commit() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        let core = RATE;
        let plain = Word { text: "short untimed draft".into(), at: core, together: false };
        draft.update_complete(Some(vec![plain.clone()]), core, 3 * RATE, false);
        assert_eq!(texts(draft.displayed(&tail)), ["short untimed draft"]);
        assert_eq!(draft.stable, 1); // A block of untimed text is not an overlap anchor.
        assert!(draft.commit_revision(None, core + 1, &tail).is_none());
        draft.update_complete(Some(vec![plain]), core, 3 * RATE, false);
        assert_eq!(texts(&draft.commit_revision(None, core, &tail).unwrap()), ["short untimed draft"]);
    }

    #[test]
    fn a_recovered_rolling_draft_without_a_complete_window_is_not_committable() {
        let tail = Tail::default();
        let mut draft = Draft::default();
        for origin_ms in [4_000, 6_400] {
            draft.update_rolling(&tail, Some(vec![at_ms("two", 7_200), at_ms("anchors", 7_600)]),
                RATE, origin_ms * 16, (origin_ms + 6_000) * 16);
        }
        assert_eq!(texts(draft.displayed(&tail)), ["two", "anchors"]);
        assert!(draft.commit_revision(None, RATE, &tail).is_none());
        assert!(draft.displayed(&tail).is_empty());
    }

    #[test]
    fn timed_overlap_keeps_distinct_repeats_and_revises_one_tail() {
        let tail = Tail { words: vec![word("reference", 1000), word("B", 8000), word("B", 12000)], end: 16000, ..Tail::default() };
        let next = vec![word("B", 8100), word("B", 12300), word("42", 17000)];
        let words = tail.revised(next, 16000, 5000);
        assert_eq!(words.iter().map(|word| word.text.as_str()).collect::<Vec<_>>(), ["reference", "B", "B", "42"]);
    }
    #[test]
    fn revises_alphanumeric_reference_across_a_forced_cut() {
        let mut tail = Tail::default();
        let cut = 24 * RATE;
        let stable = tail.commit(vec![word("reference", cut - 2 * RATE), word("B", cut - 2400)], cut);
        assert_eq!(stable[0].text, "reference");
        let revised = tail.revised(vec![word("B42", cut - 2300), word("confirmed", cut + 11000)], cut, cut - OVERLAP);
        assert_eq!(revised.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["B42", "confirmed"]);
        assert!(revised[0].together);
    }

    #[test]
    fn keeps_the_digit_after_a_seam_when_mlx_combines_spelled_digits() {
        let tail = Tail {
            words: vec![word("is", 528_800), word("K", 532_640), word("seven.", 537_760)],
            end: 547_200,
            ..Tail::default()
        };
        let next = vec![word("is", 531_840), word("K76,", 535_680), word("read", 554_880)];
        let revised = tail.revised(next, 547_200, 515_200);
        assert_eq!(revised.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["is", "K76,", "read"]);
        assert!(!extends_identifier(&[word("K", 1), word("today", 2)], "k", "k76"));
        assert!(!extends_identifier(&[word("K", 1), word("eight", 2)], "k", "k76"));
    }

    #[test]
    fn short_pause_connects_and_long_pause_breaks() {
        let tail = Tail { words: vec![word("reference", 12000)], end: RATE, ..Tail::default() };
        let next = RATE + 8000;
        assert!(tail.revised(vec![word("B42", next)], next, 0).last().unwrap().together);
        let next = 3 * RATE;
        assert!(!tail.revised(vec![word("B42", next)], next, next).last().unwrap().together);
    }

    #[test]
    fn untimed_text_cannot_claim_an_overlap() {
        let result = TimestampedResult { text: "B42".into(), tokens: vec![" B".into(), "42".into()], timestamps: vec![0.5] };
        assert!(timed_words(&result, 0, RATE).is_none());
        let result = TimestampedResult { timestamps: vec![0.5, 0.6], ..result };
        let words = timed_words(&result, RATE, RATE).unwrap();
        assert_eq!((words[0].text.as_str(), words[0].at), ("B42", 24_000));
    }

    #[tokio::test]
    async fn mailbox_coalesces_preview_and_drains_bounded_commits() {
        let mailbox = Arc::new(Mailbox::default());
        let producer = Producer(mailbox.clone());
        let window = |core, draft| Window { samples: Vec::new(), origin: core, core, epoch: 0, draft };
        producer.send(window(0, true));
        producer.send(window(1, true));
        let (draft, generation) = mailbox.next().await.unwrap();
        assert_eq!(draft.core, 1);
        producer.send(window(2, true));
        assert!(mailbox.draft_is_current(generation));
        for i in 0..MAX_COMMITS { assert!(producer.send(window(i, false))); }
        assert!(!mailbox.draft_is_current(generation));
        assert!(!producer.send(window(MAX_COMMITS, false)));
        producer.send(window(MAX_COMMITS + 1, true));
        drop(producer);
        for i in 0..MAX_COMMITS { assert_eq!(mailbox.next().await.unwrap().0.core, i); }
        assert!(mailbox.next().await.is_none());
        assert_eq!(mailbox.rejected(), 1);
    }

    #[tokio::test]
    async fn boundary_and_producer_close_invalidate_in_flight_drafts() {
        let mailbox = Arc::new(Mailbox::default());
        let producer = Producer(mailbox.clone());
        let draft = || Window { samples: Vec::new(), origin: 0, core: 0, epoch: 0, draft: true };
        assert!(producer.send(draft()));
        let (_, generation) = mailbox.next().await.unwrap();
        producer.discard_draft();
        assert!(!mailbox.draft_is_current(generation));
        assert!(producer.send(draft()));
        let (_, generation) = mailbox.next().await.unwrap();
        drop(producer);
        assert!(!mailbox.draft_is_current(generation));
    }

    #[tokio::test]
    async fn full_mailbox_keeps_the_final_phrase_and_wakes_on_consumer_exit() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let mailbox = Arc::new(Mailbox::default());
        let producer = Producer(mailbox.clone());
        let consumer = Consumer(mailbox.clone());
        let window = |core| Window { samples: Vec::new(), origin: core, core, epoch: 0, draft: false };
        for i in 0..MAX_COMMITS {
            assert!(producer.send(window(i)));
        }
        {
            let mut flush = std::pin::pin!(producer.send_final(window(MAX_COMMITS)));
            poll_fn(|cx| {
                assert!(flush.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            }).await;
            assert_eq!(mailbox.next().await.unwrap().0.core, 0);
            assert!(flush.await);
        }
        assert_eq!(mailbox.rejected(), 0);
        let mut flush = std::pin::pin!(producer.send_final(window(MAX_COMMITS + 1)));
        poll_fn(|cx| {
            assert!(flush.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        }).await;
        drop(consumer);
        assert!(!flush.await);
        for i in 1..=MAX_COMMITS {
            assert_eq!(mailbox.next().await.unwrap().0.core, i);
        }
    }

    #[tokio::test]
    async fn sustained_commit_lag_survives_short_vad_gaps_and_clears_after_recovery() {
        let mailbox = Arc::new(Mailbox::default());
        let producer = Producer(mailbox.clone());
        let window = |core| Window { samples: Vec::new(), origin: core, core, epoch: 0, draft: false };
        assert!(producer.send(window(RATE)));
        assert_eq!(mailbox.next().await.unwrap().0.core, RATE);
        assert!(producer.send(window(3 * RATE)));

        let start = Instant::now();
        let mut delay = Delay::default();
        let lag = || mailbox.oldest_commit().map(|core| 7 * RATE - core);
        assert_eq!(lag(), Some(6 * RATE));
        assert!(!delay.update(start, lag(), true, true));
        assert!(!delay.update(start + Duration::from_secs(1), lag(), true, false));
        let later = start + Duration::from_secs(3);
        assert!(delay.update(later, lag(), true, true));
        assert!(!delay.update(later, lag(), true, false));
        assert!(delay.update(later, lag(), true, true));
        assert!(!delay.update(later, lag(), false, true));
        assert!(!delay.update(later, lag(), true, true));

        assert_eq!(mailbox.next().await.unwrap().0.core, 3 * RATE);
        assert_eq!(lag(), Some(4 * RATE));
        drop(producer);
        assert!(mailbox.next().await.is_none());
        assert!(!delay.update(later, lag(), true, true));
    }
}
