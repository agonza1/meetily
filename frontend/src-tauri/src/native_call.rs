#[repr(C)]
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct Activity {
    // 0 marks active but unattributed streams (not safe as evidence of inactivity).
    pub(crate) family: i32,
    pub(crate) input: u32,
    pub(crate) output: u32,
}

// The countdown grants one start. Closing the panel or cancelling can revoke
// that exact grant while model and device preparation is still in progress.
struct StartPermit(std::sync::Mutex<Option<uuid::Uuid>>);

impl StartPermit {
    fn issue(&self) -> uuid::Uuid {
        let permit = uuid::Uuid::new_v4();
        *self.0.lock().unwrap() = Some(permit);
        permit
    }

    fn take(&self, permit: uuid::Uuid) -> bool {
        let mut pending = self.0.lock().unwrap();
        if *pending != Some(permit) {
            return false;
        }
        pending.take();
        true
    }

    fn clear(&self) {
        self.0.lock().unwrap().take();
    }
}

static START_PERMIT: StartPermit = StartPermit(std::sync::Mutex::new(None));

#[tauri::command]
pub(crate) fn prepare_native_call_start() -> uuid::Uuid {
    START_PERMIT.issue()
}

#[tauri::command]
pub(crate) fn cancel_native_call_start(permit: uuid::Uuid) {
    START_PERMIT.take(permit);
}

pub(crate) fn take_native_call_start(permit: uuid::Uuid) -> bool {
    START_PERMIT.take(permit)
}

pub(crate) fn clear_native_call_start() {
    START_PERMIT.clear();
}

pub(crate) fn confirms_duplex(rows: &[Activity], family: i32) -> bool {
    family > 0
        && rows.iter().any(|row| row.family == family && row.input != 0)
        && rows.iter().any(|row| row.family == family && row.output != 0)
}

pub(crate) fn confirms_inactive(rows: &[Activity], family: i32) -> bool {
    rows.iter().all(|row| row.family > 0 &&
        (row.family != family || (row.input == 0 && row.output == 0)))
}

pub(crate) fn manual_candidate(rows: &[Activity]) -> Option<i32> {
    // Another input can be a competing call. Playback alone cannot establish one.
    let mut family = None;
    for row in rows {
        if row.family <= 0 && (row.input != 0 || row.output != 0) {
            return None;
        }
        if row.input != 0 {
            if family.is_some_and(|prior| prior != row.family) {
                return None;
            }
            family = Some(row.family);
        }
    }
    family.filter(|&family| confirms_duplex(rows, family))
}

#[tauri::command]
pub(crate) async fn native_call_activity() -> Result<Vec<Activity>, String> {
    tauri::async_runtime::spawn_blocking(read_activity)
        .await
        .map_err(|_| "Could not read audio process activity.".to_string())?
}

fn read_activity() -> Result<Vec<Activity>, String> {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn meetily_process_activity(rows: *mut Activity, capacity: u32) -> i32;
        }
        let mut rows = vec![Activity::default(); 512];
        // C writes at most capacity repr(C) rows and retains no references.
        let count = unsafe { meetily_process_activity(rows.as_mut_ptr(), rows.len() as u32) };
        match count {
            -1 => Err("This Mac does not expose audio process metadata.".into()),
            n if n < 0 => Err("Could not read audio process activity.".into()),
            n => {
                rows.truncate(n as usize);
                Ok(rows)
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        return crate::audio::capture::pulse_enumerator::call_activity()
            .map_err(|_| "Could not read PulseAudio or PipeWire activity.".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        return windows_activity();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    Err("Call detection is unavailable on this platform.".into())
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EndOffer {
    pub recording_id: uuid::Uuid,
    pub seconds: u64,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EndCompletion {
    recording_id: uuid::Uuid,
    meeting_id: Option<String>,
}

static COMPLETIONS: std::sync::Mutex<Vec<EndCompletion>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn publish_completion<R: tauri::Runtime>(app: &tauri::AppHandle<R>, recording_id: uuid::Uuid, meeting_id: Option<String>) {
    use tauri::Emitter;
    {
        let mut completions = COMPLETIONS.lock().unwrap();
        if completions.iter().any(|result| result.recording_id == recording_id) {
            return;
        }
        completions.push(EndCompletion { recording_id, meeting_id });
    }
    let _ = app.emit("native-call-end-completed", ());
}

#[tauri::command]
pub(crate) async fn native_call_end_completions() -> Vec<EndCompletion> {
    COMPLETIONS.lock().unwrap().clone()
}

#[tauri::command]
pub(crate) async fn acknowledge_native_call_end(recording_id: uuid::Uuid) {
    COMPLETIONS.lock().unwrap().retain(|result| result.recording_id != recording_id);
}

#[cfg(target_os = "windows")]
fn windows_activity() -> Result<Vec<Activity>, String> {
    extern "C" {
        fn meetily_windows_process_activity(rows: *mut Activity, capacity: u32) -> i32;
    }
    let mut rows = vec![Activity::default(); 512];
    // The native probe writes at most capacity entries and retains no pointers.
    let count = unsafe { meetily_windows_process_activity(rows.as_mut_ptr(), rows.len() as u32) };
    if count < 0 {
        return Err("Could not read Windows audio sessions.".into());
    }
    rows.truncate(count as usize);
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_or_hidden_countdown_cannot_start_after_native_preparation() {
        let permits = StartPermit(std::sync::Mutex::new(None));
        let cancelled = permits.issue();
        assert!(permits.take(cancelled));
        assert!(!permits.take(cancelled));

        let hidden = permits.issue();
        permits.clear();
        let reopened = permits.issue();
        assert!(!permits.take(hidden));
        assert!(permits.take(reopened));
        assert!(!permits.take(reopened));
    }

    #[test]
    fn auto_start_requires_fresh_duplex_from_the_same_family() {
        let row = |family, input, output| Activity { family, input, output };
        assert!(confirms_duplex(&[row(1, 1, 0), row(1, 0, 1)], 1));
        assert!(!confirms_duplex(&[row(1, 1, 0), row(2, 0, 1)], 1));
        assert!(!confirms_duplex(&[row(1, 0, 1)], 1));
        assert!(!confirms_duplex(&[], 1));
        assert!(!confirms_duplex(&[row(0, 1, 1)], 0));
    }

    #[test]
    fn either_owned_direction_or_unattributed_activity_blocks_expiry() {
        let row = |family, input, output| Activity { family, input, output };
        assert!(confirms_inactive(&[], 1));
        assert!(confirms_inactive(&[row(2, 1, 1)], 1));
        assert!(!confirms_inactive(&[row(1, 1, 0)], 1));
        assert!(!confirms_inactive(&[row(1, 0, 1)], 1));
        assert!(!confirms_inactive(&[row(0, 1, 0)], 1));
    }

    #[test]
    fn manual_association_requires_one_unambiguous_input_family_with_playback() {
        let row = |family, input, output| Activity { family, input, output };
        assert_eq!(manual_candidate(&[row(1, 1, 0), row(1, 0, 1), row(2, 0, 1)]), Some(1));
        assert_eq!(manual_candidate(&[]), None);
        assert_eq!(manual_candidate(&[row(1, 1, 0), row(2, 0, 1)]), None);
        assert_eq!(manual_candidate(&[row(1, 1, 1), row(2, 1, 1)]), None);
        assert_eq!(manual_candidate(&[row(1, 1, 1), row(2, 1, 0)]), None);
        assert_eq!(manual_candidate(&[row(1, 1, 1), row(0, 0, 1)]), None);
        assert!(confirms_duplex(&[row(1, 1, 1), row(0, 0, 1)], 1));
    }
}
