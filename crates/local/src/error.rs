//! Errors of the local library. Messages are Spanish and safe to show to the user.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LocalError {
    /// A scan is already running; two scans cannot share the index.
    #[error("Ya hay un escaneo de la biblioteca en curso")]
    ScanInProgress,
}
