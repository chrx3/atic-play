//! Typed errors of the external-provider host.
//!
//! The `Display` text is Spanish and safe to show: it never carries adapter paths, urls,
//! tokens or stderr contents. Callers must keep secrets out of the details they pass in.

use play_provider::ProviderError;
use thiserror::Error;

/// Why a call to an external adapter failed.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ExternalError {
    /// The manifest or the adapter directory is unusable.
    #[error("El adaptador no es válido: {0}")]
    Invalid(String),
    /// The adapter is known but the user has not approved it (or the approval expired).
    #[error("Falta aprobar este adaptador de un tercero antes de usarlo")]
    ConsentRequired,
    /// The cryptographic hash of the executable changed since the approval.
    #[error("El programa del adaptador cambió desde que lo aprobaste; vuelve a revisarlo")]
    HashChanged,
    /// The adapter speaks another major protocol version.
    #[error("El adaptador habla otra versión del protocolo")]
    Incompatible,
    /// The adapter is disabled after repeated crashes.
    #[error("El adaptador está desactivado por fallos repetidos")]
    Disabled,
    /// The adapter process is not running or died.
    #[error("El adaptador no está disponible: {0}")]
    Unavailable(String),
    /// The adapter answered with a typed JSON-RPC error.
    #[error("{0}")]
    Adapter(RpcError),
    /// The call timed out or the transport failed.
    #[error("Problema de conexión: {0}")]
    Network(String),
    /// The request was cancelled.
    #[error("Se canceló la petición")]
    Cancelled,
}

impl ExternalError {
    /// Short Spanish detail without secrets, for logs.
    pub fn log_detail(&self) -> String {
        match self {
            Self::Invalid(detail) | Self::Unavailable(detail) | Self::Network(detail) => detail.clone(),
            Self::Adapter(error) => format!("código {}", error.code),
            Self::ConsentRequired => "consentimiento pendiente".into(),
            Self::HashChanged => "hash distinto".into(),
            Self::Incompatible => "versión incompatible".into(),
            Self::Disabled => "desactivado".into(),
            Self::Cancelled => "cancelado".into(),
        }
    }
}

/// A JSON-RPC error object, with the application codes of the external-provider protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// Milliseconds to wait before retrying (`RATE_LIMITED` only).
    pub retry_after_ms: Option<u64>,
    /// Spanish text for the user (`INTERNAL` only); never carries secrets.
    pub user_message: Option<String>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), retry_after_ms: None, user_message: None }
    }

    pub fn parse_error() -> Self {
        Self::new(-32700, "parse error")
    }

    pub fn invalid_request() -> Self {
        Self::new(-32600, "invalid request")
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("unknown method: {method}"))
    }

    pub fn invalid_params(detail: &str) -> Self {
        Self::new(-32602, format!("invalid params: {detail}"))
    }

    pub fn internal(user_message_es: &str) -> Self {
        Self {
            code: 1008,
            message: "internal error".into(),
            retry_after_ms: None,
            user_message: Some(user_message_es.into()),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            1001 => f.write_str("Falta iniciar sesión"),
            1002 => f.write_str("No se encontró"),
            1003 => f.write_str("Demasiadas peticiones; intenta de nuevo en un rato"),
            1004 => f.write_str("Problema de conexión con el servicio"),
            1005 => f.write_str("Se agotó el tiempo de espera"),
            1006 => f.write_str("Este servicio no permite esto"),
            1007 => f.write_str("Se canceló la petición"),
            1008 => {
                if let Some(text) = self.user_message.as_deref().filter(|text| !text.is_empty()) {
                    write!(f, "No disponible: {text}")
                } else {
                    f.write_str("Algo salió mal en el adaptador")
                }
            }
            _ => write!(f, "El adaptador respondió con el error {}", self.code),
        }
    }
}

impl std::error::Error for RpcError {}

/// Turns a typed adapter error into the provider error the UI shows.
pub fn provider_error_of(error: &ExternalError) -> ProviderError {
    match error {
        ExternalError::Invalid(detail) => ProviderError::Other(detail.clone()),
        ExternalError::ConsentRequired => {
            ProviderError::Other("este adaptador necesita tu aprobación antes de usarse".into())
        }
        ExternalError::HashChanged => {
            ProviderError::Other("el adaptador cambió y necesita tu aprobación de nuevo".into())
        }
        ExternalError::Incompatible => {
            ProviderError::Other("el adaptador habla otra versión del protocolo".into())
        }
        ExternalError::Disabled => {
            ProviderError::Unavailable("el adaptador está desactivado por fallos repetidos".into())
        }
        ExternalError::Unavailable(detail) => ProviderError::Unavailable(detail.clone()),
        ExternalError::Network(detail) => ProviderError::Network(detail.clone()),
        ExternalError::Cancelled => ProviderError::Other("se canceló la petición".into()),
        ExternalError::Adapter(rpc) => match rpc.code {
            1001 => ProviderError::SignedOut,
            1002 => ProviderError::NotFound,
            1006 => ProviderError::Unsupported,
            1003 | 1004 | 1005 | 1008 => {
                let detail = rpc.to_string();
                let detail = detail.strip_prefix("No disponible: ").unwrap_or(&detail);
                let detail = detail.strip_prefix("Problema de conexión con el servicio").unwrap_or(detail);
                if rpc.code == 1004 || rpc.code == 1005 {
                    ProviderError::Network(detail.to_string())
                } else {
                    ProviderError::Unavailable(detail.to_string())
                }
            }
            _ => ProviderError::Other(format!("el adaptador respondió con el error {}", rpc.code)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_spanish_and_carry_no_secrets() {
        assert_eq!(ExternalError::ConsentRequired.to_string(), "Falta aprobar este adaptador de un tercero antes de usarlo");
        assert_eq!(RpcError::new(1001, "x").to_string(), "Falta iniciar sesión");
        assert_eq!(RpcError::new(1002, "x").to_string(), "No se encontró");
        assert_eq!(RpcError::new(1006, "x").to_string(), "Este servicio no permite esto");
        assert_eq!(RpcError::new(1007, "x").to_string(), "Se canceló la petición");
        assert_eq!(
            RpcError::internal("se cayó el servicio").to_string(),
            "No disponible: se cayó el servicio"
        );
    }

    #[test]
    fn mapping_covers_every_variant() {
        assert_eq!(provider_error_of(&ExternalError::Adapter(RpcError::new(1001, "a"))), ProviderError::SignedOut);
        assert_eq!(provider_error_of(&ExternalError::Adapter(RpcError::new(1002, "a"))), ProviderError::NotFound);
        assert_eq!(provider_error_of(&ExternalError::Adapter(RpcError::new(1006, "a"))), ProviderError::Unsupported);
        assert!(matches!(
            provider_error_of(&ExternalError::Adapter(RpcError::new(1004, "a"))),
            ProviderError::Network(_)
        ));
        assert!(matches!(
            provider_error_of(&ExternalError::Adapter(RpcError::new(1003, "a"))),
            ProviderError::Unavailable(_)
        ));
        assert!(matches!(provider_error_of(&ExternalError::Disabled), ProviderError::Unavailable(_)));
        assert!(matches!(provider_error_of(&ExternalError::Cancelled), ProviderError::Other(_)));
    }
}
