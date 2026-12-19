#[cfg(target_os = "macos")]
#[path = "../calendar_auth.rs"]
mod calendar_auth;
#[cfg(target_os = "macos")]
#[path = "../calendar_broker.rs"]
mod calendar_broker;
#[cfg(target_os = "macos")]
#[path = "../calendar_oauth.rs"]
mod calendar_oauth;

// The native Keychain interaction flag is scoped to the process.
#[cfg(target_os = "macos")]
mod utils {
    pub(crate) static KEYCHAIN_INTERACTION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

#[cfg(target_os = "macos")]
mod service {
    use crate::calendar_auth::{
        authorize, catalog, keychain, refresh_token, revoke, Credential, Failure,
    };
    use crate::calendar_broker::{requirement, Reply, HELPER_ID, LEGACY_SERVICE};
    use std::{
        ffi::{c_char, c_int, CStr, CString},
        sync::OnceLock,
        time::Duration,
    };
    use tokio::runtime::Runtime;

    const APP_ID: &str = "com.meetily.transcript-qa";
    const SERVICE: &str = HELPER_ID;
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();

    async fn access(restore: bool) -> Result<Reply, Failure> {
        let saved = keychain(SERVICE.into(), Credential::Read, restore).await?;
        let (refresh, migrating) = match saved {
            Some(token) => (token, false),
            None if restore => {
                let legacy = keychain(LEGACY_SERVICE.into(), Credential::Read, true)
                    .await?
                    .ok_or(Failure::Reconnect)?;
                (legacy, true)
            }
            None => return Err(Failure::Keychain),
        };
        let mut token = refresh_token(&refresh).await?;
        if let Some(replacement) = token.refresh_token.take().or(migrating.then_some(refresh)) {
            keychain(SERVICE.into(), Credential::Write(replacement), restore).await?;
        }
        if migrating {
            // Preserve the existing grant until its replacement has been saved.
            // A legacy ACL can prevent silent deletion. Disconnect retries it.
            let _ = keychain(LEGACY_SERVICE.into(), Credential::Delete, false).await;
        }
        Ok(Reply::Access(token.into()))
    }

    async fn connect() -> Result<Reply, Failure> {
        let mut token = authorize().await?;
        let refresh = token
            .refresh_token
            .take()
            .filter(|value| !value.is_empty())
            .ok_or(Failure::Reconnect)?;
        let calendars = tokio::time::timeout(Duration::from_secs(15), catalog(&token.access_token))
            .await
            .map_err(|_| Failure::Unavailable)??;
        if !calendars.iter().any(|calendar| calendar.primary) {
            return Err(Failure::Unavailable);
        }
        keychain(SERVICE.into(), Credential::Write(refresh), true).await?;
        Ok(Reply::Access(token.into()))
    }

    async fn disconnect() -> Result<Reply, Failure> {
        // Read both before deleting either, so a denied legacy prompt leaves the
        // disconnect retry able to revoke both grants.
        let current = keychain(SERVICE.into(), Credential::Read, true).await?;
        let legacy = keychain(LEGACY_SERVICE.into(), Credential::Read, true).await?;
        let mut seen = None;
        let mut revoked = false;
        for token in [current, legacy].into_iter().flatten() {
            if seen.as_ref() != Some(&token) {
                revoked |= revoke(&token).await;
                seen = Some(token);
            }
        }
        keychain(SERVICE.into(), Credential::Delete, true).await?;
        keychain(LEGACY_SERVICE.into(), Credential::Delete, true).await?;
        Ok(Reply::Disconnected(revoked))
    }

    extern "C" fn perform(operation: *const c_char) -> *mut c_char {
        let result = std::panic::catch_unwind(|| {
            let operation = unsafe { CStr::from_ptr(operation) };
            let runtime = RUNTIME.get().ok_or(Failure::HelperUnavailable)?;
            runtime.block_on(async {
                match operation.to_bytes() {
                    b"access" => access(false).await,
                    b"restore" => access(true).await,
                    b"connect" => connect().await,
                    b"disconnect" => disconnect().await,
                    _ => Err(Failure::HelperUnavailable),
                }
            })
        })
        .unwrap_or(Err(Failure::HelperUnavailable));
        serde_json::to_vec(&result)
            .ok()
            .and_then(|bytes| CString::new(bytes).ok())
            .map_or(std::ptr::null_mut(), CString::into_raw)
    }

    extern "C" fn destroy(body: *mut c_char) {
        drop(unsafe { CString::from_raw(body) });
    }

    pub(crate) fn run() -> Result<(), Failure> {
        #[link(name = "meetily_calendar_broker", kind = "static")]
        unsafe extern "C" {
            fn meetily_calendar_broker_listen(
                service: *const c_char,
                peer_requirement: *const c_char,
                perform: extern "C" fn(*const c_char) -> *mut c_char,
                destroy: extern "C" fn(*mut c_char),
            ) -> c_int;
        }
        let service = CString::new(SERVICE).expect("valid Calendar helper service name");
        let peer = requirement(APP_ID)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| Failure::HelperUnavailable)?;
        RUNTIME
            .set(runtime)
            .map_err(|_| Failure::HelperUnavailable)?;
        let _ = unsafe {
            meetily_calendar_broker_listen(service.as_ptr(), peer.as_ptr(), perform, destroy)
        };
        Err(Failure::HelperUnavailable)
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    if let Err(error) = service::run() {
        eprintln!("{}", error.message());
    }
    std::process::exit(1);
}
