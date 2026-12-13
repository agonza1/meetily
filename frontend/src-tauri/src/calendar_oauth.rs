use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use url::Url;

const LIST_SCOPE: &str = "https://www.googleapis.com/auth/calendar.calendarlist.readonly";
const EVENT_SCOPE: &str = "https://www.googleapis.com/auth/calendar.events.readonly";
const CALLBACK: &str = "/calendar/oauth/callback";

pub(crate) struct Authorization {
    state: Option<String>,
    pub verifier: String,
    pub redirect: Url,
    pub consent_url: Url,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Callback {
    Code(String),
    Declined,
    Invalid,
}

fn random_secret() -> Result<String, &'static str> {
    let mut bytes = [0; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| "Could not initialize Google authorization.")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ))
}

impl Authorization {
    pub(crate) fn new(client_id: &str, loopback_port: u16) -> Result<Self, &'static str> {
        let state = random_secret()?;
        let verifier = random_secret()?;
        let redirect = Url::parse(&format!("http://127.0.0.1:{loopback_port}{CALLBACK}"))
            .map_err(|_| "Could not configure Google authorization.")?;
        let mut consent_url = Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap();
        consent_url.query_pairs_mut().extend_pairs([
            ("client_id", client_id),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            ("scope", &format!("{LIST_SCOPE} {EVENT_SCOPE}")),
            ("access_type", "offline"),
            ("prompt", "consent select_account"),
            ("state", &state),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge(&verifier)),
        ]);
        Ok(Self {
            state: Some(state),
            verifier,
            redirect,
            consent_url,
        })
    }

    pub(crate) fn callback(&mut self, request_target: &str) -> Callback {
        let Some(expected_state) = self.state.as_deref() else {
            return Callback::Invalid;
        };
        let Some(query) = request_target.strip_prefix(&format!("{CALLBACK}?")) else {
            return Callback::Invalid;
        };
        if query.contains('#') {
            return Callback::Invalid;
        }
        let mut url = self.redirect.clone();
        url.set_query(Some(query));
        let (mut state, mut code, mut error) = (None, None, None);
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "error" => &mut error,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Callback::Invalid;
            }
        }
        if state.as_deref() != Some(expected_state) {
            return Callback::Invalid;
        }
        let result = match (code, error) {
            (Some(code), None) if !code.is_empty() => Callback::Code(code.into_owned()),
            (None, Some(error)) if !error.is_empty() => Callback::Declined,
            _ => Callback::Invalid,
        };
        if result != Callback::Invalid {
            self.state = None;
        }
        result
    }
}

pub(crate) fn has_calendar_scopes(scopes: &str) -> bool {
    let scopes: std::collections::HashSet<_> = scopes.split_ascii_whitespace().collect();
    scopes.len() == 2 && scopes.contains(LIST_SCOPE) && scopes.contains(EVENT_SCOPE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_example_and_consent_has_only_read_scopes() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let grant = Authorization::new("synthetic-client", 31337).unwrap();
        let pairs: std::collections::HashMap<_, _> = grant.consent_url.query_pairs().collect();
        assert!(has_calendar_scopes(&pairs["scope"]));
        assert!(!has_calendar_scopes(LIST_SCOPE));
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["code_challenge"], challenge(&grant.verifier));
        assert_eq!(
            pairs["redirect_uri"],
            "http://127.0.0.1:31337/calendar/oauth/callback"
        );
        assert!(!grant.consent_url.as_str().contains(&grant.verifier));
    }

    #[test]
    fn callback_requires_the_exact_path_and_one_matching_state() {
        let mut grant = Authorization::new("synthetic-client", 31337).unwrap();
        let state = grant.state.clone().unwrap();
        for target in [
            format!("/wrong?state={state}&code=synthetic"),
            format!("{CALLBACK}?state=wrong&code=synthetic"),
            format!("{CALLBACK}?code=synthetic"),
            format!("{CALLBACK}?state={state}&state={state}&code=synthetic"),
            format!("{CALLBACK}?state={state}&code=synthetic&error=access_denied"),
        ] {
            assert_eq!(grant.callback(&target), Callback::Invalid);
        }
        let target = format!("{CALLBACK}?state={state}&code=synthetic");
        assert_eq!(grant.callback(&target), Callback::Code("synthetic".into()));
        assert_eq!(grant.callback(&target), Callback::Invalid);
        let mut cancelled = Authorization::new("synthetic-client", 31337).unwrap();
        let state = cancelled.state.clone().unwrap();
        assert_eq!(
            cancelled.callback(&format!("{CALLBACK}?state={state}&error=access_denied")),
            Callback::Declined
        );
    }
}
