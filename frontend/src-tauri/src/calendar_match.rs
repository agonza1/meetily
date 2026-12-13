use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use std::collections::HashMap;

pub(crate) const EVENT_FIELDS: &str = "nextPageToken,items(iCalUID,recurringEventId,originalStartTime(dateTime),summary,status,start(dateTime),end(dateTime),attendees(email,responseStatus))";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventPage {
    pub next_page_token: Option<String>,
    #[serde(default)]
    items: Vec<GoogleEvent>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEvent {
    #[serde(rename = "iCalUID")]
    uid: Option<String>,
    recurring_event_id: Option<String>,
    original_start_time: Option<EventTime>,
    summary: Option<String>,
    status: Option<String>,
    start: Option<EventTime>,
    end: Option<EventTime>,
    #[serde(default)]
    attendees: Vec<Attendee>,
}

#[derive(Deserialize)]
struct EventTime {
    #[serde(rename = "dateTime")]
    date_time: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Attendee {
    email: Option<String>,
    #[serde(rename = "responseStatus")]
    response_status: Option<String>,
}

impl EventPage {
    pub(crate) fn into_occurrences(self, account: &str) -> impl Iterator<Item = Occurrence> + '_ {
        self.items.into_iter().filter_map(move |event| {
            let start = event.start?.date_time?;
            let end = event.end?.date_time?;
            let slot = if event.recurring_event_id.is_some() || event.original_start_time.is_some()
            {
                event.original_start_time.and_then(|time| time.date_time)
            } else {
                Some(start)
            };
            Some(Occurrence {
                uid: event.uid,
                slot,
                start,
                end,
                title: event.summary?,
                excluded: event.status.as_deref() == Some("cancelled"),
                declined: event.attendees.iter().any(|attendee| {
                    attendee
                        .email
                        .as_deref()
                        .is_some_and(|email| email.eq_ignore_ascii_case(account))
                        && attendee.response_status.as_deref() == Some("declined")
                }),
            })
        })
    }
}

pub(crate) struct Occurrence {
    pub uid: Option<String>,
    pub slot: Option<DateTime<Utc>>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub title: String,
    pub excluded: bool,
    pub declined: bool,
}

pub(crate) fn title_at(events: &[Occurrence], at: DateTime<Utc>) -> Option<&str> {
    let declined: std::collections::HashSet<_> = events
        .iter()
        .filter(|event| event.declined && !event.excluded)
        .filter_map(|event| {
            Some((
                event.uid.as_deref().filter(|uid| !uid.trim().is_empty())?,
                event.slot?,
            ))
        })
        .collect();
    let mut identified = HashMap::new();
    let mut unique = None;
    for event in events {
        let title = event.title.trim();
        if event.excluded
            || event.declined
            || title.is_empty()
            || event.end <= event.start
            || at >= event.end
            || event.start - at > Duration::minutes(5)
        {
            continue;
        }
        if let (Some(uid), Some(slot)) = (&event.uid, event.slot) {
            if !uid.trim().is_empty() {
                if declined.contains(&(uid.as_str(), slot)) {
                    continue;
                }
                let schedule = (event.start, event.end, title);
                if let Some(previous) = identified.insert((uid.as_str(), slot), schedule) {
                    if previous != schedule {
                        return None;
                    }
                    continue;
                }
            }
        }
        if unique.replace(title).is_some() {
            return None;
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(minutes * 60, 0).unwrap()
    }

    fn event(slot: i64, start: i64) -> Occurrence {
        Occurrence {
            uid: Some("synthetic-series".into()),
            slot: Some(time(slot)),
            start: time(start),
            end: time(start + 30),
            title: " Test meeting ".into(),
            excluded: false,
            declined: false,
        }
    }

    #[test]
    fn early_boundary_is_inclusive_and_end_is_exclusive() {
        let events = [event(10, 10)];
        assert_eq!(title_at(&events, time(4)), None);
        assert_eq!(title_at(&events, time(5)), Some("Test meeting"));
        assert_eq!(title_at(&events, time(40)), None);
    }
    #[test]
    fn decline_vetoes_shared_copy_of_the_same_occurrence() {
        let mut primary = event(10, 20);
        primary.declined = true;
        assert_eq!(title_at(&[primary, event(10, 20)], time(20)), None);
    }

    #[test]
    fn shared_copies_merge_only_with_agreeing_slot_and_schedule() {
        assert_eq!(
            title_at(&[event(10, 20), event(10, 20)], time(18)),
            Some("Test meeting")
        );
        assert_eq!(title_at(&[event(10, 20), event(10, 21)], time(18)), None);
        assert_eq!(title_at(&[event(10, 20), event(20, 20)], time(18)), None);
        let mut conflict = event(10, 20);
        conflict.title = "Different".into();
        assert_eq!(title_at(&[event(10, 20), conflict], time(18)), None);
    }

    #[test]
    fn missing_identity_does_not_merge_and_excluded_copy_does_not_veto() {
        let mut copy = event(10, 10);
        copy.slot = None;
        assert_eq!(title_at(&[event(10, 10), copy], time(10)), None);
        let mut copy = event(20, 20);
        copy.excluded = true;
        assert_eq!(
            title_at(&[event(10, 10), copy], time(20)),
            Some("Test meeting")
        );
    }

    #[test]
    fn google_page_normalizes_moved_copies_and_filters_unusable_events() {
        let timed = serde_json::json!({
            "start": {"dateTime": "2026-01-01T11:00:00-05:00"},
            "end": {"dateTime": "2026-01-01T11:30:00-05:00"},
            "originalStartTime": {"dateTime": "2026-01-01T10:00:00-05:00"},
            "recurringEventId": "local-series-id",
            "iCalUID": "series@example.test",
            "summary": "Synthetic meeting",
            "attendees": [{"email": "shared@example.test", "responseStatus": "declined"}]
        });
        let mut declined = timed.clone();
        declined["iCalUID"] = "declined".into();
        declined["attendees"][0]["email"] = "connected@example.test".into();
        let mut cancelled = timed.clone();
        cancelled["iCalUID"] = "cancelled".into();
        cancelled["status"] = "cancelled".into();
        let page: EventPage = serde_json::from_value(serde_json::json!({
            "nextPageToken": "synthetic-next",
            "items": [timed.clone(), timed, declined, cancelled,
               {"summary": "All-day", "start": {"date": "2026-01-01"}, "end": {"date": "2026-01-02"}}]
        }))
        .unwrap();
        assert_eq!(page.next_page_token.as_deref(), Some("synthetic-next"));
        let events: Vec<_> = page.into_occurrences("connected@example.test").collect();
        let at: DateTime<Utc> = "2026-01-01T15:55:00Z".parse().unwrap();
        assert_ne!(events[0].slot, Some(events[0].start));
        assert_eq!(title_at(&events, at), Some("Synthetic meeting"));
    }
}
