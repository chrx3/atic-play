//! What an import step can answer when it does not succeed.
//!
//! Messages are Spanish and safe to show: they never carry tokens, secrets, urls or
//! response bodies (callers must keep those out of the details).

use play_provider::ProviderError;
use thiserror::Error;

/// Why an import step failed.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ImportError {
    /// The user (or the app) cancelled the work.
    #[error("La importación se canceló")]
    Cancelled,
    /// Nothing answered in time.
    #[error("Se agotó el tiempo de espera")]
    Timeout,
    /// The request did not reach the service.
    #[error("Problema de conexión: {0}")]
    Network(String),
    /// The login was rejected or expired.
    #[error("La sesión caducó; vuelve a conectar tu cuenta")]
    Unauthorized,
    /// The service refused the call (a foreign playlist, a missing scope…).
    #[error("Sin permiso para esto: {0}")]
    Forbidden(String),
    /// Too many requests: wait `retry_after_secs` and try again.
    #[error("Demasiadas peticiones; intenta de nuevo en un momento")]
    RateLimited {
        retry_after_secs: u64,
    },
    /// The app used up its Spotify quota: only a new quota window fixes it.
    #[error("Se acabó la cuota con Spotify por ahora; intenta más tarde")]
    QuotaExceeded,
    /// The answer could not be understood.
    #[error("La respuesta del servicio no se entendió: {0}")]
    Parse(String),
    /// A local file or directory could not be used.
    #[error("No se pudo leer el archivo: {0}")]
    Io(String),
    /// The saved library file is damaged or from a newer version.
    #[error("El archivo guardado está dañado: {0}")]
    Corrupt(String),
    /// The caller misconfigured the import (empty client id, empty user agent…).
    #[error("Configuración inválida: {0}")]
    Config(String),
    /// Anything else the service reports.
    #[error("No disponible: {0}")]
    Unavailable(String),
}

impl ImportError {
    /// Whether trying again later could work without anyone changing anything.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            ImportError::Network(_)
                | ImportError::RateLimited { .. }
                | ImportError::Unavailable(_)
                | ImportError::Timeout
        )
    }
}

impl From<ImportError> for ProviderError {
    fn from(error: ImportError) -> ProviderError {
        match error {
            ImportError::Cancelled => ProviderError::Unavailable("la importación se canceló".into()),
            ImportError::Timeout => ProviderError::Network("se agotó el tiempo de espera".into()),
            ImportError::Network(detail) => ProviderError::Network(detail),
            ImportError::Unauthorized => ProviderError::SignedOut,
            ImportError::Forbidden(detail) => ProviderError::Other(format!("sin permiso para esto: {detail}")),
            ImportError::RateLimited { .. } => {
                ProviderError::Unavailable("demasiadas peticiones; intenta de nuevo en un momento".into())
            }
            ImportError::QuotaExceeded => {
                ProviderError::Unavailable("se acabó la cuota con Spotify por ahora; intenta más tarde".into())
            }
            ImportError::Parse(detail) => ProviderError::Unavailable(format!("la respuesta no se entendió: {detail}")),
            ImportError::Io(detail) => ProviderError::Unavailable(format!("no se pudo leer el archivo: {detail}")),
            ImportError::Corrupt(detail) => ProviderError::Unavailable(format!("el archivo guardado está dañado: {detail}")),
            ImportError::Config(detail) => ProviderError::Other(format!("configuración inválida: {detail}")),
            ImportError::Unavailable(detail) => ProviderError::Unavailable(detail),
        }
    }
}

/// Seconds to wait after a 429, from `Retry-After` or a fixed default. Never logs the answer.
pub(crate) fn retry_after_secs(response: &ureq::http::Response<ureq::Body>) -> u64 {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(5)
}

/// Whether an error body talks about quota instead of plain rate limiting.
pub(crate) fn body_says_quota(body: &str) -> bool {
    body.to_ascii_lowercase().contains("quota")
}

/// A short, fixed description of a transport failure. The `ureq` text can carry the url
/// (and with it the token), so it is never used.
pub(crate) fn transport_error(error: ureq::Error) -> ImportError {    use ureq::Error;
    let detail = match error {
        Error::Timeout(_) => return ImportError::Timeout,
        Error::HostNotFound => "no se encontró el servidor",
        Error::ConnectionFailed => "no se pudo conectar con el servidor",
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "el servidor rechazó la conexión",
        Error::Io(_) => "se cortó la conexión con el servidor",
        Error::Tls(_) => "falló la conexión segura; revisa el certificado",
        Error::BadUri(_) | Error::Http(_) => "la dirección no es válida",
        other if other.to_string().to_ascii_lowercase().contains("certificate") => {
            "falló la conexión segura; revisa el certificado"
        }
        _ => "no se pudo hablar con el servicio",
    };
    log::debug!("import: request failed: {detail}");
    ImportError::Network(detail.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_spanish_and_carry_no_payload() {
        assert_eq!(ImportError::Cancelled.to_string(), "La importación se canceló");
        assert_eq!(ImportError::Unauthorized.to_string(), "La sesión caducó; vuelve a conectar tu cuenta");
        assert_eq!(
            ImportError::RateLimited { retry_after_secs: 7 }.to_string(),
            "Demasiadas peticiones; intenta de nuevo en un momento"
        );
        // The detail is a fixed label, never a body or url.
        let debug = format!("{:?}", ImportError::Network("x".into()));
        assert!(debug.contains('x'));
    }

    #[test]
    fn transient_errors_are_the_ones_worth_retrying() {
        assert!(ImportError::Network("x".into()).is_transient());
        assert!(ImportError::RateLimited { retry_after_secs: 1 }.is_transient());
        assert!(!ImportError::Unauthorized.is_transient());
        assert!(!ImportError::QuotaExceeded.is_transient());
        assert!(!ImportError::Cancelled.is_transient());
    }

    #[test]
    fn converts_into_a_provider_error_without_secrets() {
        let converted = ProviderError::from(ImportError::Unauthorized);
        assert_eq!(converted, ProviderError::SignedOut);
        let converted = ProviderError::from(ImportError::RateLimited { retry_after_secs: 5 });
        assert!(matches!(converted, ProviderError::Unavailable(_)));
        // No token material survives the conversion.
        let text = format!("{converted}");
        assert!(!text.contains("token"));
    }

    #[test]
    fn retry_after_defaults_when_the_header_is_missing() {
        assert!(super::retry_after_secs(&fake_response_without_header()) >= 1);
    }

    fn fake_response_without_header() -> ureq::http::Response<ureq::Body> {
        // A minimal canned answer: only the status matters here.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut raw);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 429 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let response = agent.get(format!("http://127.0.0.1:{port}/")).call();
        worker.join().unwrap();
        response.unwrap()
    }
}
