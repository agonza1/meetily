#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

fn main() {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == "--local-voice-evidence") {
            app_lib::run_local_voice_worker(args);
        }
    }
    // Ignore invocations from a previously installed native messaging host.
    #[cfg(target_os = "macos")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|origin| origin.as_encoded_bytes().starts_with(b"chrome-extension://"))
    {
        return;
    }
    app_lib::run();
}
