//! What a provider call can answer when it does not succeed.

use thiserror::Error;

/// Why a provider call failed. The `Display` text is Spanish and safe to show to the user: it
/// never carries tokens, urls or server internals (callers must keep those out of the details).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderError {
    /// The provider needs an account and the session is missing or expired.
    #[error("Falta iniciar sesión")]
    SignedOut,
    /// The provider cannot do this at all (see its capabilities).
    #[error("Este servicio no permite esto")]
    Unsupported,
    /// The item does not exist in this provider.
    #[error("No se encontró")]
    NotFound,
    /// The request did not reach the service.
    #[error("Problema de conexión: {0}")]
    Network(String),
    /// The service answered, but cannot serve this right now.
    #[error("No disponible: {0}")]
    Unavailable(String),
    #[error("Algo salió mal: {0}")]
    Other(String),
}

impl ProviderError {
    pub fn is_signed_out(&self) -> bool {
        matches!(self, ProviderError::SignedOut)
    }

    /// Whether trying again later (or another provider) could work without anyone changing
    /// anything.
    pub fn is_transient(&self) -> bool {
        matches!(self, ProviderError::Network(_) | ProviderError::Unavailable(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_spanish_and_carry_the_detail() {
        assert_eq!(ProviderError::SignedOut.to_string(), "Falta iniciar sesión");
        assert_eq!(
            ProviderError::Network("tiempo agotado".into()).to_string(),
            "Problema de conexión: tiempo agotado"
        );
        assert_eq!(
            ProviderError::Unavailable("mantención".into()).to_string(),
            "No disponible: mantención"
        );
    }

    #[test]
    fn transient_errors_are_the_ones_worth_retrying() {
        assert!(ProviderError::Network(String::new()).is_transient());
        assert!(ProviderError::Unavailable(String::new()).is_transient());
        assert!(!ProviderError::NotFound.is_transient());
        assert!(!ProviderError::SignedOut.is_transient());
        assert!(ProviderError::SignedOut.is_signed_out());
    }
}
