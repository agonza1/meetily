use crate::calendar_oauth::{has_calendar_scopes, Authorization, Callback};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{sync::OnceLock, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub(crate) const API: &str = "https://www.googleapis.com/calendar/v3/";
const MAX_PAGES: usize = 20;
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
static CLIENT: OnceLock<Client> = OnceLock::new();

pub(crate) fn client_id() -> Option<&'static str> {
    option_env!("MEETILY_GOOGLE_CALENDAR_CLIENT_ID").filter(|id| !id.is_empty())
}

pub(crate) fn client() -> &'static Client {
    CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("Google HTTPS client")
    })
}

pub(crate) enum Credential {
    Read,
    Write(String),
    Delete,
}

pub(crate) async fn keychain(
    service: String,
    operation: Credential,
    interactive: bool,
) -> Result<Option<String>, Failure> {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        {
            use security_framework::{os::macos::keychain::SecKeychain, passwords::*};
            let _interaction_lock = crate::utils::KEYCHAIN_INTERACTION_LOCK
                .lock()
                .map_err(|_| Failure::Keychain)?;
            let _guard = if interactive {
                None
            } else {
                Some(SecKeychain::disable_user_interaction().map_err(|_| Failure::Keychain)?)
            };
            let can_be_missing = matches!(operation, Credential::Read | Credential::Delete);
            let result = match operation {
                Credential::Read => get_generic_password(&service, "refresh-token").map(Some),
                Credential::Write(token) => {
                    set_generic_password(&service, "refresh-token", token.as_bytes()).map(|_| None)
                }
                Credential::Delete => {
                    delete_generic_password(&service, "refresh-token").map(|_| None)
                }
            };
            match result {
                Ok(Some(bytes)) => String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| Failure::Keychain),
                Ok(None) => Ok(None),
                Err(e) if can_be_missing && e.code() == -25300 => Ok(None),
                Err(_) => Err(Failure::Keychain),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (service, operation, interactive);
            Err(Failure::Keychain)
        }
    })
    .await
    .map_err(|_| Failure::Keychain)?
}

#[derive(Deserialize)]
pub(crate) struct Token {
    pub(crate) access_token: String,
    pub(crate) refresh_token: Option<String>,
    pub(crate) expires_in: u64,
    pub(crate) scope: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct AccessToken {
    pub(crate) access_token: String,
    pub(crate) expires_in: u64,
}

impl From<Token> for AccessToken {
    fn from(token: Token) -> Self {
        Self {
            access_token: token.access_token,
            expires_in: token.expires_in,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Failure {
    Keychain,
    Reconnect,
    Configuration,
    HelperUnavailable,
    Cancelled,
    Unauthorized,
    Unavailable,
}

impl Failure {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Keychain => {
                "Allow this build to use your saved Google Calendar connection in macOS Keychain."
            }
            Self::Reconnect => {
                "Google Calendar access expired or was revoked. Reconnect to restore access."
            }
            Self::Configuration => "This build could not authenticate its Google Calendar client.",
            Self::HelperUnavailable => "The Calendar credential helper is unavailable.",
            Self::Cancelled => "Google Calendar connection was cancelled or timed out.",
            Self::Unauthorized | Self::Unavailable => {
                "Google Calendar could not be reached. Try again later."
            }
        }
    }
}

pub(crate) fn exchange_failure(code: Option<&str>) -> Failure {
    match code {
        Some("invalid_grant") => Failure::Reconnect,
        Some("invalid_client" | "unauthorized_client" | "deleted_client" | "invalid_scope") => {
            Failure::Configuration
        }
        _ => Failure::Unavailable,
    }
}

async fn exchange(form: &[(&str, &str)]) -> Result<Token, Failure> {
    let mut form = form.to_vec();
    if let Some(public_client_secret) =
        option_env!("MEETILY_GOOGLE_CALENDAR_CLIENT_SECRET").filter(|s| !s.is_empty())
    {
        form.push(("client_secret", public_client_secret));
    }
    let response = client()
        .post(TOKEN_URL)
        .form(&form)
        .send()
        .await
        .map_err(|_| Failure::Unavailable)?;
    if !response.status().is_success() {
        #[derive(Deserialize)]
        struct OAuthError {
            error: String,
        }
        let error = response.json::<OAuthError>().await.ok();
        return Err(exchange_failure(
            error.as_ref().map(|error| error.error.as_str()),
        ));
    }
    let token: Token = response.json().await.map_err(|_| Failure::Unavailable)?;
    if token
        .scope
        .as_deref()
        .is_some_and(|scope| !has_calendar_scopes(scope))
        || token.access_token.is_empty()
    {
        return Err(Failure::Reconnect);
    }
    Ok(token)
}

async fn callback(
    listener: TcpListener,
    mut authorization: Authorization,
) -> Result<String, Failure> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let (mut connection, _) = listener.accept().await.map_err(|_| Failure::Unavailable)?;
            let read = async {
                let mut line = Vec::new();
                while line.len() < 8192 {
                    let byte = connection.read_u8().await.ok()?;
                    if byte == b'\n' { return String::from_utf8(line).ok(); }
                    line.push(byte);
                }
                None
            };
            let line = tokio::time::timeout(Duration::from_secs(2), read).await.ok().flatten();
            let parsed = line.as_deref().and_then(|line| {
                let mut parts = line.split_ascii_whitespace();
                (parts.next()? == "GET").then(|| parts.next()).flatten()
            }).map(|target| authorization.callback(target)).unwrap_or(Callback::Invalid);
            let (status, body) = match &parsed {
                Callback::Code(_) => ("200 OK", "Return to Meetily to finish connecting Google Calendar."),
                Callback::Declined => ("200 OK", "Google Calendar was not connected. Return to Meetily."),
                Callback::Invalid => ("400 Bad Request", "Invalid authorization callback."),
            };
            let response = format!("HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let _ = tokio::time::timeout(Duration::from_secs(1), connection.write_all(response.as_bytes())).await;
            match parsed {
                Callback::Code(code) => return Ok(code),
                Callback::Declined => return Err(Failure::Cancelled),
                Callback::Invalid => continue,
            }
        }
    }).await.map_err(|_| Failure::Cancelled)?
}

pub(crate) async fn authorize() -> Result<Token, Failure> {
    let id = client_id().ok_or(Failure::Configuration)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| Failure::Unavailable)?;
    let grant = Authorization::new(
        id,
        listener
            .local_addr()
            .map_err(|_| Failure::Unavailable)?
            .port(),
    )
    .map_err(|_| Failure::Unavailable)?;
    let verifier = grant.verifier.clone();
    let redirect = grant.redirect.clone();
    open::that_detached(grant.consent_url.as_str()).map_err(|_| Failure::Unavailable)?;
    let code = callback(listener, grant).await?;
    let token = exchange(&[
        ("grant_type", "authorization_code"),
        ("client_id", id),
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", redirect.as_str()),
    ])
    .await?;
    if !token.scope.as_deref().is_some_and(has_calendar_scopes) {
        return Err(Failure::Reconnect);
    }
    Ok(token)
}

pub(crate) async fn refresh_token(refresh: &str) -> Result<Token, Failure> {
    let id = client_id().ok_or(Failure::Configuration)?;
    exchange(&[
        ("grant_type", "refresh_token"),
        ("client_id", id),
        ("refresh_token", refresh),
    ])
    .await
}

pub(crate) async fn revoke(token: &str) -> bool {
    client()
        .post("https://oauth2.googleapis.com/revoke")
        .form(&[("token", token)])
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Calendar {
    pub(crate) id: String,
    summary: String,
    #[serde(default)]
    pub(crate) primary: bool,
    access_role: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarPage {
    #[serde(default)]
    items: Vec<Calendar>,
    next_page_token: Option<String>,
}

pub(crate) async fn get<T: serde::de::DeserializeOwned>(
    url: Url,
    token: &str,
) -> Result<T, Failure> {
    let response = client()
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| Failure::Unavailable)?;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(Failure::Unauthorized);
    }
    response
        .error_for_status()
        .map_err(|_| Failure::Unavailable)?
        .json()
        .await
        .map_err(|_| Failure::Unavailable)
}

pub(crate) async fn catalog(token: &str) -> Result<Vec<Calendar>, Failure> {
    let mut calendars = Vec::new();
    let mut next: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut url = Url::parse(&format!("{API}users/me/calendarList")).unwrap();
        url.query_pairs_mut().extend_pairs([
            (
                "fields",
                "nextPageToken,items(id,summary,primary,accessRole)",
            ),
            ("showHidden", "true"),
            ("minAccessRole", "reader"),
        ]);
        if let Some(page) = next {
            url.query_pairs_mut().append_pair("pageToken", &page);
        }
        let page: CalendarPage = get(url, token).await?;
        calendars.extend(page.items);
        next = page.next_page_token;
        if next.is_none() {
            return Ok(calendars);
        }
    }
    Err(Failure::Unavailable)
}
