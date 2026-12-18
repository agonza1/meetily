// Only the optional local macOS build uses this service. The XPC request has no
// credentials or meeting data, including during Google consent and migration.
use crate::calendar_auth::{AccessToken, Failure};
use serde::{Deserialize, Serialize};

pub(crate) const HELPER_ID: &str = "com.meetily.transcript-qa.calendar-credentials";
pub(crate) const LEGACY_SERVICE: &str = "com.meetily.transcript-qa.google-calendar";

pub(crate) fn fingerprint() -> Option<&'static str> {
    option_env!("MEETILY_CALENDAR_HELPER_CERT_SHA1")
        .filter(|value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[cfg(target_os = "macos")]
pub(crate) fn requirement(identifier: &str) -> Result<std::ffi::CString, Failure> {
    let fingerprint = fingerprint().ok_or(Failure::HelperUnavailable)?;
    std::ffi::CString::new(format!(
        "identifier \"{identifier}\" and certificate leaf = H\"{fingerprint}\""
    ))
    .map_err(|_| Failure::HelperUnavailable)
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Reply {
    Access(AccessToken),
    Disconnected(bool),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_helper_reply_contains_only_the_short_lived_token() {
        let reply = Reply::Access(AccessToken {
            access_token: "synthetic-access".into(),
            expires_in: 90,
        });
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            serde_json::json!({
                "Access": {"access_token": "synthetic-access", "expires_in": 90}
            })
        );
    }
}
