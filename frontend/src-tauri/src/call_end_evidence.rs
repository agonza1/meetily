use std::time::{Duration, Instant};

pub(crate) const MAX_GAP: Duration = Duration::from_millis(2500);
const GRACE: Duration = Duration::from_secs(15);
const COUNTDOWN: Duration = Duration::from_secs(5);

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
    pub evidence: EndEvidence,
    pub seconds: Option<u64>,
}

pub(crate) struct EndControl<Id> {
    pub enabled: bool,
    pub generation: u64,
    pub monitor: Option<EndMonitor<Id>>,
}

impl<Id: Copy + PartialEq> EndControl<Id> {
    pub(crate) const fn new() -> Self {
        Self { enabled: false, generation: 0, monitor: None }
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.generation = self.generation.wrapping_add(1);
            self.monitor = None;
        }
    }

    pub(crate) fn arm(&mut self, generation: u64, recording_id: Id) -> bool {
        if !self.enabled || generation != self.generation {
            return false;
        }
        self.monitor = Some(EndMonitor { recording_id, evidence: EndEvidence::default(), seconds: None });
        true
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
        assert!(!control.arm(0, 1));
        control.set_enabled(true);
        assert!(control.arm(0, 1));
        offer(&mut control, 1);
        assert!(!control.keep(2));
        assert!(control.stop_allowed(1, Some(end), end));
        assert!(!control.stop_allowed(1, Some(end), end + MAX_GAP + Duration::from_millis(1)));
        assert!(control.keep(1));
        assert!(!control.stop_allowed(1, Some(end), end));

        assert!(control.arm(0, 2));
        offer(&mut control, 2);
        control.set_enabled(false);
        control.set_enabled(true);
        assert!(!control.arm(0, 3));
        assert!(control.arm(control.generation, 3));
        assert!(!control.stop_allowed(2, Some(end), end));
        assert!(!control.stop_allowed(3, None, end));
    }
}
