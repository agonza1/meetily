# Call detection

Enable **Detect possible calls** in Recordings settings or the recording panel. The optional **Start after visible countdown** setting allows Meetily to start recording automatically. On macOS, this countdown can run in the floating panel while you stay in the meeting app. Close the panel or choose **Cancel** to interrupt it. On Windows and Linux, focus changes reset the countdown. Always get participants’ consent before recording.

After an automatic start, Meetily checks audio activity for the same app. When both the microphone and playback streams have been inactive for 15 seconds, the recording panel shows a five-second countdown. If the call stays inactive, Meetily stops and saves even if the recording is paused, the panel is closed, or Meetily is not focused. Choose **Stop and save** to finish right away, or **Keep recording** to turn off automatic stopping for that recording.

The end check and save run in the desktop process; they do not depend on a window's timers. Turning off detection or automatic start disarms automatic stopping for the current recording. When Meetily returns to the foreground, it can show the saved meeting without saving it again.

Meetily uses audio-session metadata from Core Audio on macOS, WASAPI on Windows, and PulseAudio or PipeWire’s PulseAudio compatibility service on Linux. Detection requires four seconds of concurrent input and playback from one application family. A meeting lobby that opens both streams can trigger detection. The app never reads audio samples for detection.

Some apps hold a stream open after hang-up or briefly release streams during a call. Browser tabs can share audio processes, and some apps do not expose enough metadata to attribute both streams. A remaining stream from the call app, unattributed activity, a missing snapshot, or a break in polling resets the countdown. Manual recording controls remain available. Previous Chrome integration settings do not enable call detection.

## Desktop acceptance

On each platform, use a browser call and a desktop calling app plus synthetic mic and system audio. Check that detect-only offers a manual start and that an opted-in countdown starts exactly one recording. Try mute, pause, resume, and a temporary audio interruption. Hang up, close the floating panel during the countdown, and verify that the recording and transcript save once without a click. On separate recordings, check that **Stop and save** finishes immediately and **Keep recording** keeps recording without prompting again. Confirm a manually started recording never gets the end prompt.

On macOS, compile `frontend/src-tauri/src/audio/process_activity.c` with `clang -DMEETILY_ACTIVITY_PROBE -framework CoreAudio -framework CoreFoundation` to inspect the test application's audio stream directions. Pass its main PID to the probe. Use the [audio-only WebRTC sample](https://webrtc.github.io/samples/src/content/peerconnection/audio/) as a browser fixture and close the test tab when done.

On Windows and Linux, hide the main window to the tray with the panel closed before hanging up. Leave the main window hidden through finalization, then reopen it and verify that the saved meeting and transcript are available and that only one meeting was created.
