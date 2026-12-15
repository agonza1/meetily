use std::collections::BTreeMap;
use super::super::source_tracks::{Activity, BLOCK_SAMPLES_16K};
use serde::{Deserialize, Serialize};

const MAX_TURNS: usize = 200_000;
const SAMPLE_DURATION: f64 = 1.0 / 16000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attribution<'a> {
    Speaker(&'a str),
    Overlap,
    Unknown,
}

#[derive(Debug)]
struct Span {
    start: f64,
    end: f64,
    speaker: Option<String>, // None means overlapping speech; gaps are omitted.
}

#[derive(Debug)]
pub(super) struct Timeline(Vec<Span>, Vec<Turn>, Vec<SourceSpan>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SourceSpan {
    start: u64,
    end: u64,
    speaker: Option<String>,
}

use super::Turn;

#[derive(Default)]
struct Coverage<'a> {
    speaker: Option<&'a str>,
    switched: bool,
    covered: f64,
    first_speech: Option<f64>,
    overlapping: f64,
}

impl Timeline {
    pub(super) fn from_rttm(rttm: &str, file_id: &str) -> Result<Self, &'static str> {
        let mut turns = Vec::new();
        for line in rttm.lines().filter(|line| !line.trim().is_empty()) {
            if turns.len() == MAX_TURNS {
                return Err("Speaker analysis returned too many turns");
            }
            let fields: Vec<_> = line.split_ascii_whitespace().take(11).collect();
            if fields.len() != 10 || fields[..3] != ["SPEAKER", file_id, "1"] {
                return Err("Invalid speaker analysis output");
            }
            let start = parse_seconds(fields[3])?;
            let duration = parse_seconds(fields[4])?;
            let end = start + duration;
            if !end.is_finite() || end <= start {
                return Err("Invalid speaker turn interval");
            }
            let speaker = fields[7];
            if speaker.len() > 64
                || !speaker
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err("Invalid speaker identifier");
            }
            let start = (start * 16000.0).round() as u64;
            let end = (end * 16000.0).round() as u64;
            if end <= start { return Err("Invalid speaker turn interval"); }
            turns.push(Turn { start, end, speaker: speaker.to_owned() });
        }
        turns.sort_by(|a, b| (a.start, a.end, &a.speaker).cmp(&(b.start, b.end, &b.speaker)));
        Ok(Self::from_turns(turns))
    }

    pub(super) fn turns(&self) -> &[Turn] { &self.1 }

    pub(super) fn from_turns(turns: Vec<Turn>) -> Self {
        let mut events = Vec::with_capacity(turns.len() * 2);
        for turn in &turns {
            events.push((turn.start as f64 / 16000.0, turn.speaker.as_str(), 1_i32));
            events.push((turn.end as f64 / 16000.0, turn.speaker.as_str(), -1_i32));
        }
        events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

        let mut active = BTreeMap::<&str, i32>::new();
        let mut spans: Vec<Span> = Vec::new();
        let mut previous = 0.0;
        let mut events = events.into_iter().peekable();
        while let Some((at, speaker, delta)) = events.next() {
            if previous < at && !active.is_empty() {
                let speaker = (active.len() == 1).then(|| *active.first_key_value().unwrap().0);
                if let Some(last) = spans.last_mut().filter(|s| s.end == previous && s.speaker.as_deref() == speaker) {
                    last.end = at;
                } else {
                    spans.push(Span { start: previous, end: at, speaker: speaker.map(str::to_owned) });
                }
            }
            for (speaker, delta) in std::iter::once((speaker, delta)).chain(
                std::iter::from_fn(|| events.next_if(|(time, _, _)| *time == at))
                    .map(|(_, speaker, delta)| (speaker, delta)),
            ) {
                let count = active.entry(speaker).or_default();
                *count += delta;
                if *count == 0 {
                    active.remove(speaker);
                }
            }
            previous = at;
        }
        Self(spans, turns, Vec::new())
    }

    /// Names may follow a revised analysis of the same recording only when
    /// both timelines independently agree on the speaker during clear turns.
    pub(super) fn matching_speakers(&self, previous: &Self) -> BTreeMap<String, String> {
        let clear = |span: &&Span| span.speaker.is_some();
        let totals = |timeline: &Self| {
            let mut totals = BTreeMap::<String, f64>::new();
            for span in timeline.0.iter().filter(clear) {
                *totals.entry(span.speaker.clone().unwrap()).or_default() += span.end - span.start;
            }
            totals
        };
        let mut current = self.0.iter().filter(clear).peekable();
        let mut earlier = previous.0.iter().filter(clear).peekable();
        let mut pairs = BTreeMap::<(&str, &str), f64>::new();
        let mut current_shared = BTreeMap::<&str, f64>::new();
        let mut earlier_shared = BTreeMap::<&str, f64>::new();
        while let (Some(a), Some(b)) = (current.peek(), earlier.peek()) {
            let seconds = a.end.min(b.end) - a.start.max(b.start);
            if seconds > 0.0 {
                let a = a.speaker.as_deref().unwrap();
                let b = b.speaker.as_deref().unwrap();
                *pairs.entry((a, b)).or_default() += seconds;
                *current_shared.entry(a).or_default() += seconds;
                *earlier_shared.entry(b).or_default() += seconds;
            }
            if a.end <= b.end { current.next(); } else { earlier.next(); }
        }
        let current_totals = totals(self);
        let earlier_totals = totals(previous);
        pairs.into_iter().filter_map(|((a, b), shared)| {
            (shared >= 1.0
                && shared >= 0.65 * current_totals[a]
                && shared >= 0.65 * earlier_totals[b]
                && shared >= 0.95 * current_shared[a]
                && shared >= 0.95 * earlier_shared[b])
                .then(|| (a.to_owned(), b.to_owned()))
        }).collect()
    }

    pub(super) fn with_source_spans(mut self, source: Vec<SourceSpan>) -> Self {
        self.2 = source;
        self
    }

    pub(super) fn source_spans(&self, activity: &[Activity]) -> Vec<SourceSpan> {
        let mut votes = [BTreeMap::<&str, usize>::new(), BTreeMap::new()];
        for (i, role) in activity.iter().enumerate() {
            let (channel, other) = match role {
                Activity::Mic => (0, Activity::System),
                Activity::System => (1, Activity::Mic),
                _ => continue,
            };
            // Do not learn identity near a handoff or a possibly delayed copy of the other lane.
            if activity[i.saturating_sub(12)..(i + 13).min(activity.len())]
                .iter().any(|a| *a == other || *a == Activity::Both) { continue; }
            let start = i as f64 * 0.02;
            if let Attribution::Speaker(id) = self.attribute(start, start + 0.02) {
                *votes[channel].entry(id).or_default() += 1;
            }
        }
        let anchor = |votes: &BTreeMap<&str, usize>| {
            let (&id, &count) = votes.iter().max_by_key(|(_, count)| *count)?;
            (count >= 25 && count * 10 >= votes.values().sum::<usize>() * 9).then(|| id.to_owned())
        };
        let system_samples = votes[1].values().sum::<usize>();
        let mic = anchor(&votes[0]).filter(|id| {
            system_samples >= 25 && votes[1].get(id.as_str()).copied().unwrap_or(0) * 10 <= system_samples
        });
        // A stable microphone identity does not require a single remote speaker.
        let system = mic.as_ref().and_then(|_| anchor(&votes[1]));
        let mut spans: Vec<SourceSpan> = Vec::new();
        for (i, role) in activity.iter().enumerate() {
            let speaker = match role {
                Activity::Mic => mic.as_ref(),
                Activity::System => system.as_ref(),
                Activity::Both => None,
                Activity::Quiet => continue,
            };
            // Concurrent energy still warrants uncertainty when no speaker anchor can be trusted.
            if speaker.is_none() && *role != Activity::Both { continue; }
            let start = i as u64 * BLOCK_SAMPLES_16K;
            let end = start + BLOCK_SAMPLES_16K;
            if let Some(last) = spans.last_mut().filter(|s| s.end == start && s.speaker.as_ref() == speaker) {
                last.end = end;
            } else {
                spans.push(SourceSpan { start, end, speaker: speaker.cloned() });
            }
        }
        spans
    }

    /// Uses a real word or row interval in the saved audio clock. A broad row
    /// crossing a turn is deliberately left unattributed, even if one speaker dominates.
    pub(super) fn attribute(&self, start: f64, end: f64) -> Attribution<'_> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            return Attribution::Unknown;
        }
        let coverage = self.coverage(start, end);
        if coverage.overlapping > SAMPLE_DURATION {
            return Attribution::Overlap;
        }
        if !coverage.switched && coverage.covered >= (end - start) * 0.8 {
            if let Some(speaker) = coverage.speaker {
                return Attribution::Speaker(speaker);
            }
        }
        Attribution::Unknown
    }

    pub(super) fn word(&self, start: f64, end: f64) -> Attribution<'_> {
        const BLIP: f64 = 0.025;
        if !start.is_finite() || !end.is_finite() || end <= start || start < 0.0 { return Attribution::Unknown; }
        let first = self.0.partition_point(|span| span.end <= start);
        let mut speaker = None;
        let mut covered = 0.0;
        let mut weak = 0.0;
        let mut switched = false;
        let mut overlap = 0.0;
        for span in self.0[first..].iter().take_while(|span| span.start < end) {
            let intersection = span.end.min(end) - span.start.max(start);
            let Some(id) = span.speaker.as_deref() else { overlap += intersection; continue; };
            // Measure the acoustic fragment, not just the part clipped by this word.
            if span.end - span.start <= BLIP + SAMPLE_DURATION {
                weak += intersection;
            } else if speaker.is_none_or(|current| current == id) {
                speaker = Some(id);
                covered += intersection;
            } else {
                switched = true;
            }
        }
        if overlap >= 0.020 || overlap >= (end - start) * 0.25 { return Attribution::Overlap; }
        let a = (start * 16000.0).round() as u64;
        let b = (end * 16000.0).round() as u64;
        let mut source = None;
        let mut consistent = true;
        let mut exclusive = 0;
        let mut both = 0;
        let first = self.2.partition_point(|span| span.end <= a);
        for span in self.2[first..].iter().take_while(|span| span.start < b) {
            let count = span.end.min(b) - span.start.max(a);
            match span.speaker.as_deref() {
                None => both += count,
                Some(id) if source.is_none_or(|s| s == id) => { source = Some(id); exclusive += count; }
                Some(_) => consistent = false,
            }
        }
        // Concurrent energy may be bleed. It is not enough to name a speaker, or to prove overlap.
        if both >= 640 { return Attribution::Unknown; }
        if !switched && covered >= (end - start) * 0.75 && weak <= BLIP + SAMPLE_DURATION {
            return speaker.map_or(Attribution::Unknown, Attribution::Speaker);
        }
        if overlap <= SAMPLE_DURATION && consistent && !switched && exclusive >= 960 && exclusive * 4 >= (b - a) * 3 {
            // A channel can contain more than one person. Source activity can fill a
            // gap, but cannot identify a word when its mono evidence disagrees.
            if let Some(id) = source.filter(|id| speaker.is_none_or(|mono| mono == *id)) {
                return Attribution::Speaker(id);
            }
        }
        Attribution::Unknown
    }

    pub(super) fn word_from_onset(&self, row_start: f64, onset: f64, next: f64) -> Attribution<'_> {
        // Start times give a local probe. Use the bounded forward interval only
        // when the onset is inconclusive, for example when the speaker turn lags.
        let start = (onset - 0.04).max(row_start);
        let near = self.word(start, next.min(onset + 0.08));
        if near != Attribution::Unknown { return near; }
        let end = next.min(onset + 0.4);
        let forward = self.word(onset, end);
        if forward != Attribution::Unknown || !self.2.is_empty() { return forward; }

        // A timestamp can precede a short utterance's acoustic onset. Recover
        // it only within this word, with no competing turn in the probe.
        let coverage = self.coverage(start, end);
        if !coverage.switched && coverage.overlapping <= SAMPLE_DURATION
            && coverage.covered >= 0.12
            && coverage.first_speech.is_some_and(|first| first <= onset + 0.20)
        {
            return coverage.speaker.map_or(Attribution::Unknown, Attribution::Speaker);
        }
        Attribution::Unknown
    }

    /// Evidence for rendering a short opening gap with its sentence.
    pub(super) fn opening_hint(&self, onset: f64, segment_end: f64) -> Option<&str> {
        let start = (onset - 0.04).max(0.0);
        if self.attribute(start, (onset + 0.08).min(segment_end)) != Attribution::Unknown {
            return None;
        }
        let coverage = self.coverage(start, (onset + 0.4).min(segment_end));
        if !coverage.switched && coverage.overlapping <= SAMPLE_DURATION {
            return coverage.speaker;
        }
        None
    }

    fn coverage(&self, start: f64, end: f64) -> Coverage<'_> {
        let mut coverage = Coverage::default();
        let first = self.0.partition_point(|span| span.end <= start);
        for span in self.0[first..].iter().take_while(|span| span.start < end) {
            let intersection = end.min(span.end) - start.max(span.start);
            if let Some(speaker) = span.speaker.as_deref() {
                if coverage.speaker.is_some_and(|id| id != speaker) {
                    coverage.switched = true;
                }
                coverage.speaker = Some(speaker);
                coverage.first_speech.get_or_insert(start.max(span.start));
                coverage.covered += intersection;
            } else {
                coverage.overlapping += intersection;
            }
        }
        coverage
    }
}

fn parse_seconds(value: &str) -> Result<f64, &'static str> {
    let value: f64 = value.parse().map_err(|_| "Invalid speaker timestamp")?;
    if !value.is_finite() || value < 0.0 {
        return Err("Invalid speaker timestamp");
    }
    Ok(value.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_onset_recovers_a_short_reply_without_crossing_the_next_word() {
        let timeline = Timeline::from_turns(vec![
            Turn { start: 16_000, end: 18_000, speaker: "earlier".into() },
            Turn { start: 34_880, end: 38_720, speaker: "reply".into() },
            Turn { start: 49_000, end: 52_800, speaker: "later".into() },
        ]);
        assert_eq!(timeline.word_from_onset(0.0, 2.0, 2.8), Attribution::Speaker("reply"));
        assert_eq!(timeline.word_from_onset(0.0, 2.0, 2.1), Attribution::Unknown);
        assert_eq!(timeline.word_from_onset(0.0, 1.9, 2.8), Attribution::Unknown);

        let competing = Timeline::from_turns(vec![
            Turn { start: 32_000, end: 32_640, speaker: "earlier".into() },
            Turn { start: 34_880, end: 38_720, speaker: "reply".into() },
        ]);
        assert_eq!(competing.word_from_onset(0.0, 2.0, 2.8), Attribution::Unknown);
    }

    #[test]
    fn renamed_speakers_only_follow_clear_matching_turns() {
        let timeline = |segments: &[(u64, u64, &str)]| Timeline::from_turns(
            segments.iter().map(|&(start, end, speaker)| Turn {
                start: start * 16_000, end: end * 16_000, speaker: speaker.into(),
            }).collect(),
        );
        let previous = timeline(&[(0, 5, "Anna"), (2, 3, "Dee"), (5, 9, "Dee")]);
        let current = timeline(&[(0, 5, "second"), (5, 9, "first")]);
        assert_eq!(current.matching_speakers(&previous), BTreeMap::from([
            ("first".into(), "Dee".into()), ("second".into(), "Anna".into()),
        ]));
        let combined = timeline(&[(0, 9, "merged")]);
        assert!(combined.matching_speakers(&previous).is_empty());
    }

    #[test]
    fn word_evidence_rejects_a_blip_without_erasing_a_real_interruption() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0.98 0.020 <NA> <NA> blip <NA> <NA>\n",
            "SPEAKER meeting 1 1.00 0.800 <NA> <NA> local <NA> <NA>\n",
            "SPEAKER meeting 1 1.80 0.160 <NA> <NA> remote <NA> <NA>\n",
            "SPEAKER meeting 1 1.96 1.000 <NA> <NA> local <NA> <NA>\n",
            "SPEAKER meeting 1 2.40 0.250 <NA> <NA> remote <NA> <NA>\n",
        ), "meeting").unwrap();
        assert_eq!(timeline.word(0.98, 1.18), Attribution::Speaker("local"));
        assert_eq!(timeline.word(0.98, 1.0), Attribution::Unknown);
        assert_eq!(timeline.word(1.80, 1.96), Attribution::Speaker("remote"));
        assert_eq!(timeline.word(1.75, 1.96), Attribution::Unknown);
        assert_eq!(timeline.word(2.4, 2.65), Attribution::Overlap);
        assert_eq!(timeline.turns().len(), 5);
    }

    #[test]
    fn attaches_words_on_each_side_of_a_five_millisecond_handoff() {
        for remote_start in [15_920, 16_080] {
            let timeline = Timeline::from_turns(vec![
                Turn { start: 0, end: 16_000, speaker: "local".into() },
                Turn { start: remote_start, end: 32_000, speaker: "remote".into() },
            ]);
            assert_eq!(timeline.word(0.8, 1.0), Attribution::Speaker("local"));
            assert_eq!(timeline.word(1.0, 1.2), Attribution::Speaker("remote"));
        }
    }

    #[test]
    fn independently_anchored_sources_resolve_a_gap_but_not_concurrent_energy() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0.00 1.00 <NA> <NA> local <NA> <NA>\n",
            "SPEAKER meeting 1 1.00 1.00 <NA> <NA> remote <NA> <NA>\n",
        ), "meeting").unwrap();
        let activity = [vec![Activity::Mic; 50], vec![Activity::System; 50],
            vec![Activity::Mic; 20], vec![Activity::Both; 8]].concat();
        assert_eq!(timeline.word(2.0, 2.2), Attribution::Unknown);
        let spans = timeline.source_spans(&activity);
        let timeline = timeline.with_source_spans(spans);
        assert_eq!(timeline.word(2.0, 2.2), Attribution::Speaker("local"));
        assert_eq!(timeline.word(2.4, 2.56), Attribution::Unknown);
    }

    #[test]
    fn microphone_activity_does_not_override_another_voice_near_the_mic() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0.50 1.00 <NA> <NA> local <NA> <NA>\n",
            "SPEAKER meeting 1 2.00 1.00 <NA> <NA> remote <NA> <NA>\n",
            "SPEAKER meeting 1 4.00 0.05 <NA> <NA> guest <NA> <NA>\n",
        ), "meeting").unwrap();
        let mut activity = vec![Activity::Quiet; 210];
        activity[25..75].fill(Activity::Mic);
        activity[100..150].fill(Activity::System);
        activity[200..205].fill(Activity::Mic);
        let spans = timeline.source_spans(&activity);
        let timeline = timeline.with_source_spans(spans);
        assert_eq!(timeline.word(4.0, 4.10), Attribution::Unknown);
        assert_eq!(timeline.word(4.0, 4.05), Attribution::Speaker("guest"));
    }

    #[test]
    fn marks_concurrent_sources_uncertain_even_when_the_mono_model_misses_an_interruption() {
        let timeline = Timeline::from_rttm(
            "SPEAKER meeting 1 0.00 2.20 <NA> <NA> local <NA> <NA>", "meeting",
        ).unwrap();
        let activity = [vec![Activity::Mic; 98], vec![Activity::Both; 7], vec![Activity::System; 12]].concat();
        assert_eq!(timeline.word(1.96, 2.1), Attribution::Speaker("local"));
        let spans = timeline.source_spans(&activity);
        let timeline = timeline.with_source_spans(spans);
        assert_eq!(timeline.word(1.96, 2.1), Attribution::Unknown);
        assert_eq!(timeline.word(0.4, 0.6), Attribution::Speaker("local"));
    }

    #[test]
    fn retains_the_microphone_anchor_when_the_system_track_has_multiple_speakers() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0.00 1.60 <NA> <NA> local <NA> <NA>\n",
            "SPEAKER meeting 1 2.00 0.80 <NA> <NA> remote1 <NA> <NA>\n",
            "SPEAKER meeting 1 2.80 0.80 <NA> <NA> remote2 <NA> <NA>\n",
        ), "meeting").unwrap();
        let activity = [vec![Activity::Mic; 80], vec![Activity::Quiet; 20],
            vec![Activity::System; 80], vec![Activity::Quiet; 20], vec![Activity::Mic; 20]].concat();
        let spans = timeline.source_spans(&activity);
        let timeline = timeline.with_source_spans(spans);
        assert_eq!(timeline.word(2.1, 2.4), Attribution::Speaker("remote1"));
        assert_eq!(timeline.word(3.0, 3.3), Attribution::Speaker("remote2"));
        assert_eq!(timeline.word(4.0, 4.2), Attribution::Speaker("local"));
    }

    #[test]
    fn hints_at_a_delayed_speaker_onset_and_rejects_competing_voices() {
        let timeline = Timeline::from_rttm(
            "SPEAKER audio 1 0.7 0.2 <NA> <NA> B <NA> <NA>\n\
             SPEAKER audio 1 1.046 0.6 <NA> <NA> A <NA> <NA>\n\
             SPEAKER audio 1 2.306 1.0 <NA> <NA> A <NA> <NA>\n\
             SPEAKER audio 1 4.01 0.5 <NA> <NA> A <NA> <NA>\n\
             SPEAKER audio 1 4.09 0.4 <NA> <NA> B <NA> <NA>",
            "audio",
        ).unwrap();

        assert_eq!(timeline.attribute(0.96, 1.08), Attribution::Unknown);
        assert_eq!(timeline.opening_hint(1.0, 5.0), Some("A"));
        assert_eq!(timeline.opening_hint(2.0, 5.0), Some("A"));
        assert_eq!(timeline.opening_hint(3.9, 5.0), None);
        assert_eq!(timeline.opening_hint(4.1, 5.0), None);
    }

    #[test]
    fn aligns_real_intervals_without_assigning_a_whole_wide_window() {
        let timeline = Timeline::from_rttm(
            "SPEAKER audio 1 10 12 <NA> <NA> B <NA> <NA>\n\
             SPEAKER audio 1 0 10 <NA> <NA> A <NA> <NA>",
            "audio",
        )
        .unwrap();
        assert_eq!(timeline.attribute(1.0, 1.5), Attribution::Speaker("A"));
        assert_eq!(timeline.attribute(10.0, 10.5), Attribution::Speaker("B"));
        assert_eq!(timeline.attribute(0.0, 24.0), Attribution::Unknown);
        assert_eq!(timeline.attribute(21.5, 24.0), Attribution::Unknown);
        assert_eq!(timeline.attribute(24.0, 24.1), Attribution::Unknown);
        assert_eq!(timeline.attribute(5.0, 5.0), Attribution::Unknown);
    }

    #[test]
    fn overlap_is_not_a_speaker_and_duplicate_turns_are_not_overlap() {
        let timeline = Timeline::from_rttm(
            "SPEAKER audio 1 0 9 <NA> <NA> A <NA> <NA>\n\
             SPEAKER audio 1 1 2 <NA> <NA> A <NA> <NA>\n\
             SPEAKER audio 1 4 2 <NA> <NA> B <NA> <NA>\n\
             SPEAKER audio 1 5 2 <NA> <NA> C <NA> <NA>",
            "audio",
        )
        .unwrap();
        assert_eq!(timeline.attribute(1.0, 3.0), Attribution::Speaker("A"));
        assert_eq!(timeline.attribute(4.0, 4.1), Attribution::Overlap);
        assert_eq!(timeline.attribute(5.5, 6.5), Attribution::Overlap);
        assert_eq!(timeline.attribute(0.0, 8.0), Attribution::Overlap);
        assert_eq!(timeline.attribute(7.0, 8.0), Attribution::Speaker("A"));
    }

    #[test]
    fn malformed_results_fail_instead_of_partially_applying_labels() {
        for (record, start, duration) in [
            ("other", "0", "1"),
            ("audio", "NaN", "1"),
            ("audio", "inf", "1"),
            ("audio", "-1", "1"),
            ("audio", "0", "-1"),
            ("audio", "0", "0"),
        ] {
            assert!(Timeline::from_rttm(
                &format!("SPEAKER {record} 1 {start} {duration} <NA> <NA> A <NA> <NA>"),
                "audio",
            )
            .is_err());
        }
        assert_eq!(
            Timeline::from_rttm("", "audio").unwrap().attribute(0.0, 1.0),
            Attribution::Unknown,
        );
    }
}
