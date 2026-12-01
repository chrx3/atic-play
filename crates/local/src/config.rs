//! How a local library is set up.

use std::path::PathBuf;

/// Which ReplayGain value `stream` reports as `gain_db`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GainMode {
    /// Track gain, falling back to album gain when the file has no track gain.
    #[default]
    Track,
    /// Album gain, falling back to track gain. Keeps the dynamics between the songs of an album.
    Album,
    /// No normalization: `gain_db` is always 0.
    Off,
}

#[derive(Clone, Debug)]
pub struct LocalConfig {
    /// Folders to scan, recursively. A root that cannot be read (an unplugged drive, say) keeps
    /// its songs in the library until it is readable again.
    pub roots: Vec<PathBuf>,
    /// JSON file that remembers what the last scan found, so opening the app is instant and
    /// rescans only read the files that changed. Its parent folder is created on the first
    /// save, and a sibling `<file stem>-covers` folder holds the covers extracted from tags.
    pub index_path: PathBuf,
    /// Id of this provider instance (see `play_provider::ids::is_valid_provider_id`).
    pub provider_id: String,
    /// Name for the UI.
    pub name: String,
    pub gain_mode: GainMode,
}

impl LocalConfig {
    /// Default id `local` and name "Biblioteca local".
    pub fn new(roots: Vec<PathBuf>, index_path: PathBuf) -> Self {
        Self {
            roots,
            index_path,
            provider_id: "local".into(),
            name: "Biblioteca local".into(),
            gain_mode: GainMode::default(),
        }
    }
}
