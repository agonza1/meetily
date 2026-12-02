#[repr(C)]
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct Activity {
    // 0 marks active but unattributed streams (not safe as evidence of inactivity).
    pub(crate) family: i32,
    pub(crate) input: u32,
    pub(crate) output: u32,
}

#[tauri::command]
pub(crate) async fn native_call_activity() -> Result<Vec<Activity>, String> {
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
        return tauri::async_runtime::spawn_blocking(crate::audio::capture::pulse_enumerator::call_activity)
            .await
            .map_err(|_| "Could not read audio process activity.".to_string())?
            .map_err(|_| "Could not read PulseAudio or PipeWire activity.".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        return tauri::async_runtime::spawn_blocking(windows_activity)
            .await
            .map_err(|_| "Could not read Windows audio sessions.".to_string())?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    Err("Call detection is unavailable on this platform.".into())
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
