use crate::calendar_auth::{
    authorize, catalog, client_id, get, keychain, refresh_token, revoke, AccessToken, Calendar,
    Credential, Failure, API,
};
use crate::calendar_broker_client::{self as calendar_broker, Operation};
use crate::calendar_match::{title_at, EventPage, Occurrence, EVENT_FIELDS};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, Runtime, WebviewWindow};

const MAX_PAGES: usize = 20;
static SESSION: tokio::sync::Mutex<Session> =
    tokio::sync::Mutex::const_new(Session { access: None });
static SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
static PREFERENCES_REVISION: AtomicU64 = AtomicU64::new(0);

pub(crate) struct StartTitle {
    name: Option<String>,
    generated: bool,
}

impl StartTitle {
    pub(crate) fn new(name: Option<String>, generated: bool) -> Self {
        Self { name, generated }
    }

    pub(crate) fn configured(&self) -> bool {
        self.name.is_some()
    }
    pub(crate) fn resolve<R: Runtime>(
        self,
        app: &AppHandle<R>,
    ) -> (String, bool, Option<PendingTitle>) {
        let at = Utc::now();
        let eligible = self.generated || self.name.is_none();
        let (name, from_google) = self.resolve_with(at, recording_title);
        let pending = if eligible && !from_google {
            PendingTitle::start(app, at)
        } else {
            None
        };
        (name, from_google, pending)
    }

    fn resolve_with(
        self,
        at: DateTime<Utc>,
        lookup: impl FnOnce(DateTime<Utc>) -> Option<String>,
    ) -> (String, bool) {
        if self.generated || self.name.is_none() {
            if let Some(title) = lookup(at) {
                return (title, true);
            }
        }
        (
            self.name.unwrap_or_else(|| {
                format!(
                    "Meeting {}",
                    at.with_timezone(&chrono::Local).format("%Y-%m-%d_%H-%M-%S")
                )
            }),
            false,
        )
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Preferences {
    #[serde(default)]
    account: Option<String>,
    connected: bool,
    #[serde(default)]
    cleanup_pending: bool,
    enabled: bool,
    selected: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Recovery {
    Keychain,
    Reconnect,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct View {
    configured: bool,
    connected: bool,
    cleanup_pending: bool,
    account: Option<String>,
    enabled: bool,
    selected: Vec<String>,
    calendars: Vec<Calendar>,
    problem: Option<&'static str>,
    recovery: Option<Recovery>,
}

struct Session {
    access: Option<(String, Instant)>,
}

struct Snapshot {
    events: Vec<Occurrence>,
    sampled: DateTime<Utc>,
    expires: Instant,
}

pub(crate) fn recording_title(at: DateTime<Utc>) -> Option<String> {
    // Capture never waits on a Calendar worker, network request, or credential operation.
    let guard = SNAPSHOT.try_lock().ok()?;
    guard.as_ref()?.title(at, Instant::now())
}

impl Snapshot {
    fn title(&self, at: DateTime<Utc>, now: Instant) -> Option<String> {
        if now >= self.expires
            || at < self.sampled - chrono::Duration::minutes(1)
            || at >= self.sampled + chrono::Duration::minutes(2)
        {
            return None;
        }
        title_at(&self.events, at).map(str::to_owned)
    }
}

fn clear_snapshot() {
    if let Ok(mut snapshot) = SNAPSHOT.lock() {
        *snapshot = None;
    }
}

fn invalidate_titles() {
    PREFERENCES_REVISION.fetch_add(1, Ordering::SeqCst);
    clear_snapshot();
}

pub(crate) struct PendingTitle {
    at: DateTime<Utc>,
    revision: u64,
    result: tokio::sync::oneshot::Receiver<String>,
}

impl PendingTitle {
    fn start<R: Runtime>(app: &AppHandle<R>, at: DateTime<Utc>) -> Option<Self> {
        if !cfg!(target_os = "macos") || client_id().is_none() {
            return None;
        }
        let (path, service) = app_paths(app).ok()?;
        let revision = PREFERENCES_REVISION.load(Ordering::SeqCst);
        let (mut send, result) = tokio::sync::oneshot::channel();
        tauri::async_runtime::spawn(async move {
            let lookup = async {
                for attempt in 0..2 {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    let lookup = async {
                        let mut session = SESSION.lock().await;
                        if revision != PREFERENCES_REVISION.load(Ordering::SeqCst) {
                            return Ok(None);
                        }
                        let prefs = load(&path).await.map_err(|_| Failure::Unavailable)?;
                        if !prefs.connected || !prefs.enabled || prefs.selected.is_empty() {
                            return Ok(None);
                        }
                        let events = selected_events(&mut session, &prefs, &service, at).await?;
                        Ok(title_at(&events, at).map(str::to_owned))
                    };
                    match tokio::time::timeout(Duration::from_secs(12), lookup).await {
                        Ok(Ok(title)) => return title,
                        Ok(Err(Failure::Unavailable | Failure::Unauthorized)) | Err(_) => {}
                        Ok(Err(_)) => return None,
                    }
                }
                None
            };
            let title = tokio::select! {
                _ = send.closed() => None,
                title = lookup => title,
            };
            if let Some(title) = title {
                let _ = send.send(title);
            }
        });
        Some(Self {
            at,
            revision,
            result,
        })
    }

    pub(crate) fn take(mut self) -> Option<String> {
        // A settings change or disconnect invalidates the result for this recording.
        if self.revision != PREFERENCES_REVISION.load(Ordering::SeqCst) {
            return None;
        }
        self.result
            .try_recv()
            .ok()
            .or_else(|| recording_title(self.at))
    }
}

fn app_paths<R: Runtime>(app: &AppHandle<R>) -> Result<(PathBuf, String), String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|_| "Calendar settings are unavailable.")?;
    Ok((
        dir.join("google-calendar.json"),
        format!("{}.google-calendar", app.config().identifier),
    ))
}

fn settings_window<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), String> {
    if cfg!(target_os = "macos") && window.label() == "main" {
        Ok(())
    } else {
        Err("Google Calendar settings are unavailable here.".into())
    }
}

async fn load(path: &PathBuf) -> Result<Preferences, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "Could not read Calendar settings.".into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Preferences::default()),
        Err(_) => Err("Could not read Calendar settings.".into()),
    }
}

async fn save(path: &PathBuf, prefs: &Preferences) -> Result<(), String> {
    let result = async {
        let bytes = serde_json::to_vec(prefs)?;
        tokio::fs::create_dir_all(path.parent().expect("settings directory")).await?;
        let temporary = path.with_extension("tmp");
        tokio::fs::write(&temporary, bytes).await?;
        tokio::fs::rename(temporary, path).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    result.map_err(|_| "Could not save Calendar settings.".into())
}

impl Session {
    fn remember(&mut self, token: AccessToken) {
        self.access = Some((
            token.access_token,
            Instant::now() + Duration::from_secs(token.expires_in.saturating_sub(30).min(3600)),
        ));
    }

    async fn access(&mut self, service: &str, allow_keychain_ui: bool) -> Result<&str, Failure> {
        if !self
            .access
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() < *until)
        {
            self.access = None;
            let access = if calendar_broker::configured(service) {
                let operation = if allow_keychain_ui {
                    Operation::Restore
                } else {
                    Operation::Access
                };
                calendar_broker::request(operation).await?.access()?
            } else {
                let refresh = keychain(service.into(), Credential::Read, allow_keychain_ui)
                    .await?
                    .ok_or(Failure::Reconnect)?;
                let token = refresh_token(&refresh).await?;
                if let Some(new_refresh) = &token.refresh_token {
                    keychain(
                        service.into(),
                        Credential::Write(new_refresh.clone()),
                        allow_keychain_ui,
                    )
                    .await?;
                }
                token.into()
            };
            self.remember(access);
        }
        self.access
            .as_ref()
            .map(|(token, _)| token.as_str())
            .ok_or(Failure::Reconnect)
    }
}

fn event_url(id: &str, from: &str, through: &str, page: Option<&str>) -> Url {
    let mut url = Url::parse(API).unwrap();
    url.path_segments_mut()
        .expect("Google base URL")
        .pop_if_empty()
        .push("calendars")
        .push(id)
        .push("events");
    url.query_pairs_mut().extend_pairs([
        ("fields", EVENT_FIELDS),
        ("singleEvents", "true"),
        ("timeMin", from),
        ("timeMax", through),
        ("maxResults", "250"),
    ]);
    if let Some(page) = page {
        url.query_pairs_mut().append_pair("pageToken", page);
    }
    url
}

fn primary_calendar(calendars: &[Calendar]) -> Option<&str> {
    calendars
        .iter()
        .find(|calendar| calendar.primary)
        .map(|calendar| calendar.id.as_str())
}

async fn events(
    token: &str,
    prefs: &Preferences,
    now: DateTime<Utc>,
) -> Result<Vec<Occurrence>, Failure> {
    let calendars = catalog(token).await?;
    let account = primary_calendar(&calendars).ok_or(Failure::Unavailable)?;
    if prefs
        .account
        .as_deref()
        .is_some_and(|previous| previous != account)
    {
        return Err(Failure::Reconnect);
    }
    let from = (now - chrono::Duration::minutes(2)).to_rfc3339();
    let through = (now + chrono::Duration::minutes(8)).to_rfc3339();
    let mut result = Vec::new();
    for id in prefs
        .selected
        .iter()
        .filter(|id| calendars.iter().any(|calendar| &calendar.id == *id))
    {
        let mut next = None;
        for _ in 0..MAX_PAGES {
            let page: EventPage =
                get(event_url(id, &from, &through, next.as_deref()), token).await?;
            next = page.next_page_token.clone();
            result.extend(page.into_occurrences(account));
            if result.len() > 5000 {
                return Err(Failure::Unavailable);
            }
            if next.is_none() {
                break;
            }
        }
        if next.is_some() {
            return Err(Failure::Unavailable);
        }
    }
    Ok(result)
}

async fn selected_events(
    session: &mut Session,
    prefs: &Preferences,
    service: &str,
    at: DateTime<Utc>,
) -> Result<Vec<Occurrence>, Failure> {
    let token = session.access(service, false).await?;
    let result = events(token, prefs, at).await;
    if result
        .as_ref()
        .is_err_and(|error| *error == Failure::Unauthorized)
    {
        session.access = None;
    }
    result
}

async fn refresh(session: &mut Session, prefs: &Preferences, service: &str) -> Result<(), Failure> {
    if !prefs.connected || !prefs.enabled || prefs.selected.is_empty() {
        clear_snapshot();
        return Ok(());
    }
    let now = Utc::now();
    match selected_events(session, prefs, service, now).await {
        Ok(events) => {
            if let Ok(mut snapshot) = SNAPSHOT.lock() {
                *snapshot = Some(Snapshot {
                    events,
                    sampled: now,
                    expires: Instant::now() + Duration::from_secs(45),
                });
            }
            Ok(())
        }
        Err(error) => {
            if matches!(
                error,
                Failure::Reconnect | Failure::Keychain | Failure::Configuration
            ) {
                clear_snapshot();
            }
            Err(error)
        }
    }
}

pub(crate) fn start_refresh<R: Runtime>(app: AppHandle<R>) {
    if !cfg!(target_os = "macos") || client_id().is_none() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let Ok((path, service)) = app_paths(&app) else {
            return;
        };
        loop {
            if let Ok(mut session) = SESSION.try_lock() {
                if let Ok(prefs) = load(&path).await {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(12),
                        refresh(&mut session, &prefs, &service),
                    )
                    .await;
                }
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
}

impl Failure {
    fn recovery(self) -> Option<Recovery> {
        match self {
            Self::Keychain => Some(Recovery::Keychain),
            Self::Reconnect => Some(Recovery::Reconnect),
            _ => None,
        }
    }
}

fn view(prefs: Preferences, catalog: Result<Vec<Calendar>, Failure>) -> View {
    let (calendars, problem, recovery) = match catalog {
        Ok(value) => (value, None, None),
        Err(error) => (vec![], Some(error.message()), error.recovery()),
    };
    let account = primary_calendar(&calendars)
        .map(str::to_owned)
        .or(prefs.account);
    View {
        configured: client_id().is_some(),
        connected: prefs.connected,
        cleanup_pending: prefs.cleanup_pending,
        account,
        enabled: prefs.enabled,
        selected: prefs.selected,
        calendars,
        problem,
        recovery,
    }
}

async fn calendar_status<R: Runtime>(
    app: &AppHandle<R>,
    allow_keychain_ui: bool,
) -> Result<View, String> {
    let mut session = SESSION.lock().await;
    let (path, service) = app_paths(app)?;
    let mut prefs = load(&path).await?;
    let result = if prefs.connected && client_id().is_some() {
        // Retry an expired access token once before asking the user to act.
        let access = if allow_keychain_ui {
            session.access(&service, true).await.map(|_| ())
        } else {
            Ok(())
        };
        let result = match access {
            Ok(()) => tokio::time::timeout(Duration::from_secs(15), async {
                let first = catalog(session.access(&service, false).await?).await;
                if first
                    .as_ref()
                    .is_err_and(|error| *error == Failure::Unauthorized)
                {
                    session.access = None;
                    return catalog(session.access(&service, false).await?).await;
                }
                first
            })
            .await
            .unwrap_or(Err(Failure::Unavailable)),
            Err(error) => Err(error),
        };
        if let Ok(calendars) = &result {
            let account =
                primary_calendar(calendars).ok_or_else(|| Failure::Unavailable.message())?;
            if prefs
                .account
                .as_deref()
                .is_some_and(|previous| previous != account)
            {
                return Ok(view(prefs, Err(Failure::Reconnect)));
            }
            if prefs.account.is_none() {
                prefs.account = Some(account.to_owned());
                save(&path, &prefs).await?;
            }
        }
        result
    } else {
        Ok(vec![])
    };
    if allow_keychain_ui && result.is_ok() {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            refresh(&mut session, &prefs, &service),
        )
        .await;
    }
    Ok(view(prefs, result))
}

#[tauri::command]
pub(crate) async fn google_calendar_status<R: Runtime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
) -> Result<View, String> {
    settings_window(&window)?;
    calendar_status(&app, false).await
}

#[tauri::command]
pub(crate) async fn google_calendar_restore_keychain<R: Runtime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
) -> Result<View, String> {
    settings_window(&window)?;
    calendar_status(&app, true).await
}

fn connected_preferences(mut previous: Preferences, account: &str) -> Preferences {
    let same_account = previous.account.as_deref().map_or_else(
        || previous.selected.iter().any(|id| id == account),
        |id| id == account,
    );
    if previous.connected && same_account {
        previous.account = Some(account.to_owned());
        return previous;
    }
    Preferences {
        account: Some(account.to_owned()),
        connected: true,
        enabled: true,
        selected: vec![account.to_owned()],
        ..Default::default()
    }
}

#[tauri::command]
pub(crate) async fn google_calendar_connect<R: Runtime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
) -> Result<View, String> {
    settings_window(&window)?;
    client_id().ok_or("This build has no Google Calendar OAuth client configured.")?;
    let mut session = SESSION
        .try_lock()
        .map_err(|_| "Calendar is busy. Try again shortly.")?;
    let (path, service) = app_paths(&app)?;
    let previous = load(&path).await?;
    if previous.cleanup_pending {
        return Err("Finish removing the previous Google Calendar credential first.".into());
    }
    let use_helper = calendar_broker::configured(&service);
    let (access, direct_credential) = if use_helper {
        let reply = calendar_broker::request(Operation::Connect)
            .await
            .map_err(Failure::message)?;
        (reply.access().map_err(Failure::message)?, None)
    } else {
        let mut token = authorize().await.map_err(Failure::message)?;
        let refresh = token
            .refresh_token
            .take()
            .filter(|s| !s.is_empty())
            .ok_or("Google did not return a refresh credential. Reconnect to try again.")?;
        (token.into(), Some(refresh))
    };
    let calendars = tokio::time::timeout(Duration::from_secs(15), catalog(&access.access_token))
        .await
        .unwrap_or(Err(Failure::Unavailable))
        .map_err(|e| e.message())?;
    let account =
        primary_calendar(&calendars).ok_or("Google did not return the primary calendar.")?;
    let was_connected = previous.connected;
    let prefs = connected_preferences(previous, account);
    if let Some(refresh_token) = direct_credential {
        keychain(service.clone(), Credential::Write(refresh_token), true)
            .await
            .map_err(Failure::message)?;
    }
    invalidate_titles();
    session.access = None;
    if let Err(error) = save(&path, &prefs).await {
        if !was_connected {
            if use_helper {
                let _ = calendar_broker::request(Operation::Disconnect).await;
            } else {
                let _ = keychain(service, Credential::Delete, false).await;
            }
        }
        return Err(error);
    }
    session.remember(access);
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        refresh(&mut session, &prefs, &service),
    )
    .await;
    Ok(view(prefs, Ok(calendars)))
}

#[tauri::command]
pub(crate) async fn google_calendar_select<R: Runtime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
    enabled: bool,
    mut selected: Vec<String>,
) -> Result<(), String> {
    settings_window(&window)?;
    if selected.len() > 50
        || selected
            .iter()
            .any(|id| id.is_empty() || id.len() > 512 || matches!(id.as_str(), "." | ".."))
    {
        return Err("Invalid calendar selection.".into());
    }
    selected.sort();
    selected.dedup();
    let mut session = SESSION.lock().await;
    let (path, service) = app_paths(&app)?;
    let mut prefs = load(&path).await?;
    if !prefs.connected {
        return Err("Connect Google Calendar first.".into());
    }
    prefs.enabled = enabled;
    prefs.selected = selected;
    save(&path, &prefs).await?;
    invalidate_titles();
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        refresh(&mut session, &prefs, &service),
    )
    .await;
    Ok(())
}

#[tauri::command]
pub(crate) async fn google_calendar_disconnect<R: Runtime>(
    app: AppHandle<R>,
    window: WebviewWindow<R>,
) -> Result<bool, String> {
    settings_window(&window)?;
    let mut session = SESSION.lock().await;
    let (path, service) = app_paths(&app)?;
    save(
        &path,
        &Preferences {
            cleanup_pending: true,
            ..Default::default()
        },
    )
    .await?;
    invalidate_titles();
    session.access = None;
    let revoked = if calendar_broker::configured(&service) {
        calendar_broker::request(Operation::Disconnect)
            .await
            .map_err(Failure::message)?
            .revoked()
            .map_err(Failure::message)?
    } else {
        let token = keychain(service.clone(), Credential::Read, true).await;
        keychain(service, Credential::Delete, true)
            .await
            .map_err(Failure::message)?;
        match token {
            Ok(Some(token)) => revoke(&token).await,
            _ => false,
        }
    };
    save(&path, &Preferences::default()).await?;
    Ok(revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar_auth::exchange_failure;

    #[test]
    fn snapshot_titles_respect_time_bounds_and_explicit_names() {
        let at = Utc::now();
        let now = Instant::now();
        let fallback =
            StartTitle::new(Some("Normal title".into()), true).resolve_with(at, |_| None);
        let snapshot = Snapshot {
            sampled: at,
            expires: now + Duration::from_secs(10),
            events: vec![Occurrence {
                uid: None,
                slot: None,
                excluded: false,
                declined: false,
                start: at,
                end: at + chrono::Duration::minutes(20),
                title: "Synthetic event".into(),
            }],
        };
        let later = StartTitle::new(None, true).resolve_with(at, |when| snapshot.title(when, now));
        assert_eq!(later, ("Synthetic event".into(), true));
        assert_eq!(fallback, ("Normal title".into(), false));
        assert!(snapshot.title(at, snapshot.expires).is_none());
        let explicit = StartTitle::new(Some("Typed title".into()), false).resolve_with(at, |_| {
            panic!("an explicit title should not look up events")
        });
        assert_eq!(explicit, ("Typed title".into(), false));
    }

    #[test]
    fn saved_titles_can_use_a_late_match_but_ignore_expired_recording_permissions() {
        let at = Utc::now();
        let revision = PREFERENCES_REVISION.load(Ordering::SeqCst);
        let (send, result) = tokio::sync::oneshot::channel();
        send.send("Late Calendar title".into()).unwrap();
        assert_eq!(
            PendingTitle {
                at,
                revision,
                result
            }
            .take()
            .as_deref(),
            Some("Late Calendar title")
        );
        let (send, result) = tokio::sync::oneshot::channel();
        send.send("Previous selection".into()).unwrap();
        assert_eq!(
            PendingTitle {
                at,
                revision: revision.wrapping_add(1),
                result
            }
            .take(),
            None
        );
        let (_send, result) = tokio::sync::oneshot::channel();
        assert_eq!(
            PendingTitle {
                at,
                revision,
                result
            }
            .take(),
            None
        );
    }

    #[test]
    fn reconnect_preserves_the_same_accounts_selections_and_does_not_carry_them_to_a_new_account() {
        let mut current = connected_preferences(Preferences::default(), "primary@example.test");
        assert!(current.enabled);
        assert_eq!(current.selected, ["primary@example.test"]);
        current.selected.push("shared@example.test".into());
        current.enabled = false;
        let current = connected_preferences(current, "primary@example.test");
        assert!(!current.enabled);
        assert_eq!(
            current.selected,
            ["primary@example.test", "shared@example.test"]
        );
        let switched = connected_preferences(current, "other@example.test");
        assert!(switched.enabled);
        assert_eq!(switched.selected, ["other@example.test"]);
    }

    #[test]
    fn keychain_access_invalid_grant_and_temporary_errors_have_distinct_recovery() {
        assert_eq!(Failure::Keychain.recovery(), Some(Recovery::Keychain));
        assert_eq!(
            exchange_failure(Some("invalid_grant")).recovery(),
            Some(Recovery::Reconnect)
        );
        assert_eq!(
            exchange_failure(Some("invalid_client")),
            Failure::Configuration
        );
        assert_eq!(
            exchange_failure(Some("temporarily_unavailable")).recovery(),
            None
        );
        assert_eq!(Failure::Unauthorized.recovery(), None);
    }

    #[test]
    fn event_query_does_not_leak_into_other_paths_or_request_private_details() {
        let url = event_url(
            "shared/calendar@example.test?#",
            "lower",
            "upper",
            Some("cursor"),
        );
        assert_eq!(
            url.path(),
            "/calendar/v3/calendars/shared%2Fcalendar@example.test%3F%23/events"
        );
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs["pageToken"], "cursor");
        assert_eq!(pairs["singleEvents"], "true");
        for field in ["description", "location", "conferenceData", "displayName"] {
            assert!(!pairs["fields"].contains(field));
        }
    }
}
