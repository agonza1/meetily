#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

fn main() {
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
