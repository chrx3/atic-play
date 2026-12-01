//! Errors of the scrobbling crate, in the user's language.
//!
//! No variant carries a secret: tokens, passwords, session keys and API secrets never reach
//! `Display`, `Debug` or any error returned to the app.

use std::fmt;

/// Which remote service an error came from. The name is the only thing shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// `https://api.listenbrainz.org`.
    ListenBrainz,
    /// `https://ws.audioscrobbler.com/2.0/`.
    LastFm,
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Service::ListenBrainz => f.write_str("ListenBrainz"),
            Service::LastFm => f.write_str("Last.fm"),
        }
    }
}

/// Something went wrong while scrobbling or importing loved tracks.
///
/// Every message is in Spanish (Chile) and safe to show: it never contains tokens, passwords,
/// session keys, API secrets or request URLs.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScrobbleError {
    /// The track has no artist or title, so there is nothing to report.
    #[error("la canción no tiene artista o título; no se puede registrar")]
    InvalidTrack,
    /// The service refused the credentials. The app must ask for a new login.
    #[error("la sesión de {service} ya no vale; vuelve a iniciar sesión")]
    NeedsLogin {
        /// Which service rejected the credentials.
        service: Service,
    },
    /// The service is throttling us. The caller should wait before trying again.
    #[error("el servicio {service} pidió esperar {retry_after_secs} s antes de reintentar")]
    RateLimited {
        /// Which service asked us to slow down.
        service: Service,
        /// How long the service asked us to wait, in seconds (capped).
        retry_after_secs: u64,
    },
    /// A failure worth retrying later: a dropped connection, a timeout, a `5xx` or a
    /// temporary Last.fm error (codes 11 and 16).
    #[error("{service} no respondió bien ({detail}); se reintentará más tarde")]
    Temporary {
        /// Which service failed.
        service: Service,
        /// A short, fixed description with no secrets or URLs.
        detail: String,
    },
    /// The service answered something we cannot fix by retrying (a bad request, an unknown
    /// Last.fm code, a body we cannot read).
    #[error("{service} devolvió un error: {detail}")]
    Api {
        /// Which service answered badly.
        service: Service,
        /// A short description with no secrets or bodies echoed back.
        detail: String,
    },
    /// The queue file on disk cannot be read or written.
    #[error("no se pudo guardar la cola de scrobbles: {0}")]
    Storage(String),
}

impl ScrobbleError {
    /// Whether trying the same request later could work.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            ScrobbleError::Temporary { .. } | ScrobbleError::RateLimited { .. }
        )
    }

    /// Whether the app must ask the user to sign in again.
    pub fn needs_login(&self) -> bool {
        matches!(self, ScrobbleError::NeedsLogin { .. })
    }
}

/// Turns a `ureq` transport failure into a [`ScrobbleError`].
///
/// The `ureq` text can carry the URL (and with it the API key), so it is never used: the
/// caller only gets one of a few fixed Spanish descriptions.
pub(crate) fn transport_error(service: Service, error: &ureq::Error) -> ScrobbleError {
    use ureq::Error;
    let detail = match error {
        Error::Timeout(_) => "se agotó el tiempo de espera",
        Error::HostNotFound => "no se encontró el servidor",
        Error::ConnectionFailed => "no se pudo conectar con el servidor",
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            "el servidor rechazó la conexión"
        }
        Error::Io(_) => "se cortó la conexión con el servidor",
        Error::Tls(_) => "falló la conexión segura",
        Error::BadUri(_) | Error::Http(_) => "la dirección del servicio no es válida",
        other if other.to_string().to_ascii_lowercase().contains("certificate") => {
            "falló la conexión segura"
        }
        _ => "no se pudo hablar con el servidor",
    };
    log::debug!("scrobble: request to {service} failed: {detail}");
    ScrobbleError::Temporary {
        service,
        detail: detail.to_string(),
    }
}

/// Whether a `ureq` failure is worth another try right away (a dropped connection).
pub(crate) fn is_transient(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_means_try_later_and_login_means_ask_again() {
        let retryable = ScrobbleError::Temporary {
            service: Service::LastFm,
            detail: "x".into(),
        };
        assert!(retryable.is_retryable());
        assert!(!retryable.needs_login());
        let login = ScrobbleError::NeedsLogin {
            service: Service::ListenBrainz,
        };
        assert!(login.needs_login());
        assert!(!login.is_retryable());
    }

    #[test]
    fn errors_show_no_secrets() {
        let errors = vec![
            ScrobbleError::InvalidTrack,
            ScrobbleError::NeedsLogin {
                service: Service::ListenBrainz,
            },
            ScrobbleError::RateLimited {
                service: Service::LastFm,
                retry_after_secs: 7,
            },
            ScrobbleError::Api {
                service: Service::LastFm,
                detail: "código 13".into(),
            },
            ScrobbleError::Storage("disco lleno".into()),
        ];
        for error in errors {
            let shown = format!("{error:?} {error}");
            assert!(!shown.contains("hunter2"), "{shown}");
            assert!(!shown.contains("Token "), "{shown}");
        }
    }
}
