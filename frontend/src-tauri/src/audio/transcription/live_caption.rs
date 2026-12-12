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

pub(crate) struct Window {
    pub samples: Vec<f32>,
    pub origin: usize,
    pub core: usize,
    pub epoch: u64,
    pub draft: bool,
}

#[derive(Default)]
struct Pending {
    commits: VecDeque<Window>,
    draft: Option<Window>,
    closed: bool,
    consumer_gone: bool,
    in_flight_commit: Option<usize>,
    rejected: u64,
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
        pending.draft = None;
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
            pending.draft = None;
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
                pending.draft = None;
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
        self.0.pending.lock().unwrap().draft = None;
    }
}

impl Mailbox {
    pub async fn next(&self) -> Option<Window> {
        loop {
            {
                let mut pending = self.pending.lock().unwrap();
                pending.in_flight_commit = None;
                if let Some(window) = pending.commits.pop_front() {
                    pending.in_flight_commit = Some(window.core);
                    self.space.notify_one();
                    return Some(window);
                }
                if let Some(window) = pending.draft.take() {
                    return Some(window);
                }
                if pending.closed {
                    return None;
                }
            }
            self.ready.notified().await;
        }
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
        assert_eq!(mailbox.next().await.unwrap().core, 1);
        for i in 0..MAX_COMMITS { assert!(producer.send(window(i, false))); }
        assert!(!producer.send(window(MAX_COMMITS, false)));
        producer.send(window(MAX_COMMITS + 1, true));
        drop(producer);
        for i in 0..MAX_COMMITS { assert_eq!(mailbox.next().await.unwrap().core, i); }
        assert!(mailbox.next().await.is_none());
        assert_eq!(mailbox.rejected(), 1);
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
            assert_eq!(mailbox.next().await.unwrap().core, 0);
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
            assert_eq!(mailbox.next().await.unwrap().core, i);
        }
    }

    #[tokio::test]
    async fn sustained_commit_lag_survives_short_vad_gaps_and_clears_after_recovery() {
        let mailbox = Arc::new(Mailbox::default());
        let producer = Producer(mailbox.clone());
        let window = |core| Window { samples: Vec::new(), origin: core, core, epoch: 0, draft: false };
        assert!(producer.send(window(RATE)));
        assert_eq!(mailbox.next().await.unwrap().core, RATE);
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

        assert_eq!(mailbox.next().await.unwrap().core, 3 * RATE);
        assert_eq!(lag(), Some(4 * RATE));
        drop(producer);
        assert!(mailbox.next().await.is_none());
        assert!(!delay.update(later, lag(), true, true));
    }
}
