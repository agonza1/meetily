# Call detection

Enable **Detect possible calls** in Recordings settings or the recording panel. The optional **Start after visible countdown** setting allows Meetily to start recording automatically. Focus changes reset the countdown. Always get participants’ consent before recording.

After an automatic start, Meetily checks audio activity for the same app. When both the microphone and playback streams have been inactive for 15 seconds, the recording panel offers **Stop and save** or **Keep recording**. Choosing **Keep recording** dismisses the prompt for that recording. You can still stop and save at any time.

Meetily uses audio-session metadata from Core Audio on macOS, WASAPI on Windows, and PulseAudio or PipeWire’s PulseAudio compatibility service on Linux. Detection requires four seconds of concurrent input and playback from one application family. The app never reads audio samples for detection.

Some apps hold a stream open after hang-up or briefly release streams during a call. Browser tabs can share audio processes, and some apps do not expose enough metadata to attribute both streams. A single remaining stream, a missing snapshot, or a break in polling cannot trigger the end prompt by itself. Manual recording controls remain available. Previous Chrome integration settings do not enable call detection.

## Desktop acceptance

On each platform, use a browser call and a desktop calling app plus synthetic mic and system audio. Check that detect-only offers a manual start and that an opted-in countdown starts exactly one recording. Try mute, pause, resume, and a temporary audio interruption. Hang up and verify both choices in the end prompt across separate recordings. Confirm **Stop and save** produces a transcript and **Keep recording** keeps the timer running without prompting again. Confirm a manually started recording never gets the end prompt.

On macOS, compile `frontend/src-tauri/src/audio/process_activity.c` with `clang -DMEETILY_ACTIVITY_PROBE -framework CoreAudio -framework CoreFoundation` to inspect the test application's audio stream directions. Pass its main PID to the probe. Use the [audio-only WebRTC sample](https://webrtc.github.io/samples/src/content/peerconnection/audio/) as a browser fixture and close the test tab when done.
