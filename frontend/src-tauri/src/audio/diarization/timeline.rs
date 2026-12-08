use std::collections::BTreeMap;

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
pub(super) struct Timeline(Vec<Span>, Vec<Turn>);

use super::Turn;

#[derive(Default)]
struct Coverage<'a> {
    speaker: Option<&'a str>,
    switched: bool,
    covered: f64,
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
        let mut spans = Vec::new();
        let mut previous = 0.0;
        let mut events = events.into_iter().peekable();
        while let Some((at, speaker, delta)) = events.next() {
            if previous < at && !active.is_empty() {
                spans.push(Span {
                    start: previous,
                    end: at,
                    speaker: (active.len() == 1)
                        .then(|| (*active.first_key_value().unwrap().0).to_owned()),
                });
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
        Self(spans, turns)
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
