use std::time::{Duration, Instant};

pub(crate) const MAX_GAP: Duration = Duration::from_millis(2500);
const GRACE: Duration = Duration::from_secs(15);
const COUNTDOWN: Duration = Duration::from_secs(5);
const ASSOCIATION_WINDOW: Duration = Duration::from_secs(30);
const SUSTAINED: Duration = Duration::from_secs(4);

#[derive(Default)]
pub(crate) struct EndEvidence {
    last_sample: Option<Instant>,
    absent_since: Option<Instant>,
    deadline: Option<Instant>,
}

impl EndEvidence {
    pub(crate) fn fresh_at(&self, now: Instant) -> bool {
        self.last_sample.is_some_and(|last| now.duration_since(last) <= MAX_GAP)
    }
    // Use probe start for the timeline: a probe begun before expiry cannot authorize a stop.
    pub(crate) fn sample(
        &mut self,
        started: Instant,
        checked: Instant,
        inactive: bool,
    ) -> Option<u64> {
        if !inactive || checked.duration_since(started) > MAX_GAP {
            *self = Self::default();
            return None;
        }
        if self.last_sample.is_some_and(|last| checked.duration_since(last) > MAX_GAP) {
            *self = Self::default();
        }
        self.last_sample = Some(started);
        let absent_since = *self.absent_since.get_or_insert(started);
        if started.duration_since(absent_since) < GRACE {
            return None;
        }
        let deadline = *self.deadline.get_or_insert(checked + COUNTDOWN);
        if started >= deadline {
            return Some(0);
        }
        let remaining = deadline.saturating_duration_since(checked);
        Some((remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)).max(1))
    }
}

pub(crate) struct EndMonitor<Id> {
    pub recording_id: Id,
    pub family: Option<i32>,
    pub auto_stop: bool,
    associate_until: Instant,
    candidate: Option<(i32, Instant, Instant)>,
    pub evidence: EndEvidence,
    pub seconds: Option<u64>,
}

impl<Id> EndMonitor<Id> {
    pub(crate) fn association_expired(&self, now: Instant) -> bool {
        self.family.is_none() && now >= self.associate_until
    }

    pub(crate) fn associate(&mut self, started: Instant, checked: Instant, family: Option<i32>) -> Option<i32> {
        let Some(family) = family.filter(|_| !self.association_expired(checked) && checked.duration_since(started) <= MAX_GAP) else {
            self.candidate = None;
            return None;
        };
        let since = match self.candidate {
            Some((prior, since, last)) if family == prior && checked.duration_since(last) <= MAX_GAP => since,
            _ => started,
        };
        self.candidate = Some((family, since, started));
        if started.duration_since(since) >= SUSTAINED {
            self.family = Some(family);
            self.candidate = None;
            return Some(family);
        }
        None
    }

    pub(crate) fn reset_sample(&mut self) -> bool {
        self.candidate = None;
        self.evidence = EndEvidence::default();
        self.seconds.take().is_some()
    }
}

pub(crate) struct EndControl<Id> {
    pub detect: bool,
    pub auto_start: bool,
    auto_stop: bool,
    pub generation: u64,
    pub monitor: Option<EndMonitor<Id>>,
    // Delivered to the offer tracker even if the recording stopped between polls.
    pub pending_claim: Option<(Id, i32)>,
}

impl<Id: Copy + PartialEq> EndControl<Id> {
    pub(crate) const fn new() -> Self {
        Self { detect: false, auto_start: false, auto_stop: false, generation: 0, monitor: None, pending_claim: None }
    }

    pub(crate) fn set_preferences(&mut self, detect: bool, auto_start: bool, auto_stop: bool) {
        if !detect || (self.auto_stop && !auto_stop) {
            self.generation = self.generation.wrapping_add(1);
            self.monitor = None;
        }
        self.detect = detect;
        self.auto_start = detect && auto_start;
        self.auto_stop = detect && auto_stop;
    }

    pub(crate) fn arm(&mut self, generation: u64, recording_id: Id, family: Option<i32>, now: Instant) -> bool {
        if !self.detect || generation != self.generation {
            return false;
        }
        if let Some(family) = family {
            self.pending_claim = Some((recording_id, family));
            if !self.auto_stop { return false; }
        }
        self.monitor = Some(EndMonitor {
            recording_id, family, auto_stop: self.auto_stop, associate_until: now + ASSOCIATION_WINDOW,
            candidate: None, evidence: EndEvidence::default(), seconds: None,
        });
        true
    }

    pub(crate) fn claim_for_poll(&mut self, seen: Option<Id>) -> Option<(Id, i32)> {
        if self.pending_claim.is_some_and(|(id, _)| Some(id) == seen) {
            self.pending_claim = None;
        }
        self.pending_claim
    }

    pub(crate) fn current(&mut self, id: Id) -> Option<&mut EndMonitor<Id>> {
        self.monitor.as_mut().filter(|monitor| monitor.recording_id == id)
    }

    pub(crate) fn keep(&mut self, id: Id) -> bool {
        if self.current(id).is_some_and(|monitor| monitor.seconds.is_some()) {
            self.monitor = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn stop_allowed(&mut self, id: Id, probe: Option<Instant>, now: Instant) -> bool {
        self.current(id).is_some_and(|monitor| match probe {
            Some(started) => monitor.seconds == Some(0) && monitor.evidence.last_sample == Some(started)
                && monitor.evidence.fresh_at(now),
            None => monitor.seconds.is_some() && monitor.evidence.fresh_at(now),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_snapshots_require_grace_and_a_fresh_probe_started_at_expiry() {
        let start = Instant::now();
        let mut end = EndEvidence::default();
        for second in 0..20 {
            let at = start + Duration::from_secs(second);
            assert_eq!(end.sample(at, at, true), if second >= 15 { Some(20 - second) } else { None });
        }
        let expiry = start + Duration::from_secs(20);
        assert_eq!(end.sample(expiry - Duration::from_millis(100), expiry, true), Some(1));
        assert_eq!(end.sample(expiry, expiry, true), Some(0));
    }

    #[test]
    fn failed_delayed_and_missing_samples_restart_grace() {
        let start = Instant::now();
        for reset in 0..3 {
            let mut end = EndEvidence::default();
            let at = |s| start + Duration::from_secs(s);
            for s in 0..20 { end.sample(at(s), at(s), true); }
            let first = match reset {
                0 => { assert_eq!(end.sample(at(20), at(20), false), None); 21 },
                1 => { assert_eq!(end.sample(at(20), at(23), true), None); 24 },
                _ => 23,
            };
            for s in first..first + 15 { assert_eq!(end.sample(at(s), at(s), true), None); }
            assert_eq!(end.sample(at(first + 15), at(first + 15), true), Some(5));
        }
    }

    #[test]
    fn cancellation_and_replacement_win_against_a_sample_not_yet_admitted() {
        let start = Instant::now();
        let offer = |control: &mut EndControl<u32>, id| {
            let monitor = control.current(id).unwrap();
            for s in 0..=20 {
                let at = start + Duration::from_secs(s);
                monitor.seconds = monitor.evidence.sample(at, at, true);
            }
        };
        let end = start + Duration::from_secs(20);
        let mut control = EndControl::new();
        assert!(!control.arm(0, 1, Some(10), start));
        control.set_preferences(true, false, true);
        assert!(control.arm(0, 1, Some(10), start));
        offer(&mut control, 1);
        assert!(!control.keep(2));
        assert!(control.stop_allowed(1, Some(end), end));
        assert!(!control.stop_allowed(1, Some(end), end + MAX_GAP + Duration::from_millis(1)));
        assert!(control.keep(1));
        assert!(!control.stop_allowed(1, Some(end), end));

        assert!(control.arm(0, 2, Some(10), start));
        offer(&mut control, 2);
        control.set_preferences(true, true, false);
        assert!(control.auto_start);
        control.set_preferences(true, false, true);
        assert!(!control.arm(0, 3, Some(11), start));
        assert!(control.arm(control.generation, 3, Some(11), start));
        assert!(!control.stop_allowed(2, Some(end), end));
        assert!(!control.stop_allowed(3, None, end));
    }

    #[test]
    fn manual_start_during_or_just_before_call_links_after_sustained_evidence() {
        for delay in [0, 3] {
            let start = Instant::now();
            let at = |s| start + Duration::from_secs(s);
            let mut control = EndControl::new();
            control.set_preferences(true, false, true);
            assert!(control.arm(0, 1, None, start));
            let monitor = control.current(1).unwrap();
            for s in 0..delay + 4 {
                assert_eq!(monitor.associate(at(s), at(s), (s >= delay).then_some(10)), None);
            }
            assert_eq!(monitor.associate(at(delay + 4), at(delay + 4), Some(10)), Some(10));
            assert_eq!(monitor.family, Some(10));
            for s in 10..15 { assert_eq!(monitor.evidence.sample(at(s), at(s), true), None); }
            assert_eq!(monitor.evidence.sample(at(15), at(15), false), None);
            for s in 16..=36 {
                monitor.seconds = monitor.evidence.sample(at(s), at(s), true);
            }
            assert!(control.stop_allowed(1, Some(at(36)), at(36)));
        }
    }

    #[test]
    fn standalone_ambiguous_failed_or_late_samples_cannot_link() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut control = EndControl::new();
        control.set_preferences(true, false, true);
        assert!(control.arm(0, 1, None, start));
        let monitor = control.current(1).unwrap();
        for s in 0..30 {
            assert_eq!(monitor.associate(at(s), at(s), (s % 3 == 0).then_some(10)), None);
        }
        assert!(monitor.association_expired(at(30)));
        assert_eq!(monitor.associate(at(29), at(32), Some(10)), None);
        assert!(!control.stop_allowed(1, None, at(32)));
    }

    #[test]
    fn start_only_claim_does_not_arm_end_and_poll_does_not_drop_unseen_claim() {
        let mut control = EndControl::new();
        control.set_preferences(true, true, false);
        assert!(!control.arm(0, 1, Some(10), Instant::now()));
        assert_eq!(control.claim_for_poll(None), Some((1, 10)));
        assert_eq!(control.claim_for_poll(Some(2)), Some((1, 10)));
        assert_eq!(control.claim_for_poll(Some(1)), None);
        assert!(!control.stop_allowed(1, None, Instant::now()));
    }
}
