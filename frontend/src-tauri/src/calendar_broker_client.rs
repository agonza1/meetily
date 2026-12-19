use crate::calendar_auth::{AccessToken, Failure};
use crate::calendar_broker::{fingerprint, Reply, LEGACY_SERVICE};
#[cfg(target_os = "macos")]
use crate::calendar_broker::{requirement, HELPER_ID};

pub(crate) fn configured(service: &str) -> bool {
    cfg!(target_os = "macos") && service == LEGACY_SERVICE && fingerprint().is_some()
}

pub(crate) enum Operation {
    Access,
    Restore,
    Connect,
    Disconnect,
}

impl Operation {
    fn name(&self) -> &'static str {
        match self {
            Self::Access => "access",
            Self::Restore => "restore",
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
        }
    }

    fn timeout(&self) -> u32 {
        match self {
            Self::Access => 12,
            Self::Restore | Self::Connect | Self::Disconnect => 155,
        }
    }
}

impl Reply {
    pub(crate) fn access(self) -> Result<AccessToken, Failure> {
        match self {
            Self::Access(token) => Ok(token),
            Self::Disconnected(_) => Err(Failure::HelperUnavailable),
        }
    }

    pub(crate) fn revoked(self) -> Result<bool, Failure> {
        match self {
            Self::Disconnected(revoked) => Ok(revoked),
            Self::Access(_) => Err(Failure::HelperUnavailable),
        }
    }
}

pub(crate) async fn request(operation: Operation) -> Result<Reply, Failure> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_char, c_int, CString};
        #[link(name = "meetily_calendar_broker", kind = "static")]
        unsafe extern "C" {
            fn meetily_calendar_broker_request(
                service: *const c_char,
                peer_requirement: *const c_char,
                operation: *const c_char,
                timeout: u32,
                response: *mut c_char,
                capacity: usize,
            ) -> c_int;
        }
        let service = CString::new(HELPER_ID).expect("valid Calendar helper name");
        let operation_name = CString::new(operation.name()).expect("valid Calendar operation");
        let peer = requirement(HELPER_ID)?;
        tokio::task::spawn_blocking(move || {
            let mut bytes = vec![0u8; 16_384];
            let written = unsafe {
                meetily_calendar_broker_request(
                    service.as_ptr(),
                    peer.as_ptr(),
                    operation_name.as_ptr(),
                    operation.timeout(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if written <= 0 {
                return Err(Failure::HelperUnavailable);
            }
            serde_json::from_slice::<Result<Reply, Failure>>(&bytes[..written as usize])
                .map_err(|_| Failure::HelperUnavailable)?
        })
        .await
        .map_err(|_| Failure::HelperUnavailable)?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = operation;
        Err(Failure::HelperUnavailable)
    }
}
