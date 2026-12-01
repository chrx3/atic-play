//! What the user chose about providers and sound quality. No secrets: credentials live in the
//! keyring (or the platform's private file), never here.
//!
//! The settings file is hand-editable and outlives versions, so reading is tolerant: a damaged
//! field falls back to its default and a damaged provider entry is skipped, without losing the
//! rest. Use [`Prefs::from_value`] for that; plain serde derive is strict.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ids::is_valid_provider_id;
use crate::quality::Quality;

/// How the provider is chosen for a song.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    /// First the provider the user listed first.
    #[default]
    Order,
    /// First the provider allowed the highest quality; the order breaks ties.
    BestQuality,
}

/// How sound is chosen. Applies to every provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioPrefs {
    /// Provider ids, most preferred first. Providers not listed go after, in the hub's order.
    pub order: Vec<String>,
    pub mode: SelectionMode,
    /// Never ask for more than this, whatever the provider allows.
    pub max_quality: Quality,
    /// Use less data: caps the quality at `data_saver_max_quality`.
    pub data_saver: bool,
    pub data_saver_max_quality: Quality,
    /// Apply the volume-normalization gain the provider reports.
    pub normalize: bool,
    /// Try the next provider when one fails.
    pub fallback: bool,
}

impl Default for AudioPrefs {
    fn default() -> Self {
        Self {
            order: Vec::new(),
            mode: SelectionMode::Order,
            max_quality: Quality::HiRes,
            data_saver: false,
            data_saver_max_quality: Quality::Normal,
            normalize: true,
            fallback: true,
        }
    }
}

/// One configured provider instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Instance id, see [`is_valid_provider_id`].
    pub id: String,
    /// The kind of service: `ytmusic`, `subsonic`, `local`…
    pub kind: String,
    pub enabled: bool,
    /// The best quality this provider may be asked for (an account tier, a metered server…).
    pub max_quality: Quality,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self { id: String::new(), kind: String::new(), enabled: true, max_quality: Quality::HiRes }
    }
}

/// Everything the settings remember about providers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub providers: Vec<ProviderConfig>,
    pub audio: AudioPrefs,
}

impl Prefs {
    /// A provider with no entry is treated as enabled with no cap (so a newly added provider
    /// works before the user touches its settings).
    pub fn config(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|config| config.id == id)
    }

    /// Reads what it can from a JSON value. Anything that is not an object, and any damaged
    /// field, gives the default for that part.
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let mut providers: Vec<ProviderConfig> = Vec::new();
        if let Some(rows) = object.get("providers").and_then(Value::as_array) {
            for row in rows {
                if let Some(config) = ProviderConfig::from_value(row) {
                    if providers.iter().all(|seen| seen.id != config.id) {
                        providers.push(config);
                    }
                }
            }
        }
        Self {
            providers,
            audio: object.get("audio").map_or_else(AudioPrefs::default, AudioPrefs::from_value),
        }
    }
}

impl AudioPrefs {
    pub fn from_value(value: &Value) -> Self {
        let default = Self::default();
        let Some(object) = value.as_object() else {
            return default;
        };
        let mut order: Vec<String> = Vec::new();
        if let Some(items) = object.get("order").and_then(Value::as_array) {
            for id in items.iter().filter_map(Value::as_str) {
                if is_valid_provider_id(id) && !order.iter().any(|seen| seen == id) {
                    order.push(id.to_string());
                }
            }
        }
        Self {
            order,
            mode: read(object, "mode").unwrap_or(default.mode),
            max_quality: read(object, "max_quality").unwrap_or(default.max_quality),
            data_saver: read(object, "data_saver").unwrap_or(default.data_saver),
            data_saver_max_quality: read(object, "data_saver_max_quality")
                .unwrap_or(default.data_saver_max_quality),
            normalize: read(object, "normalize").unwrap_or(default.normalize),
            fallback: read(object, "fallback").unwrap_or(default.fallback),
        }
    }
}

impl ProviderConfig {
    /// `None` when the entry has no usable id: it could never be routed.
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let id: String = read(object, "id")?;
        if !is_valid_provider_id(&id) {
            return None;
        }
        let default = Self::default();
        Some(Self {
            kind: read(object, "kind").unwrap_or_else(|| id.clone()),
            enabled: read(object, "enabled").unwrap_or(default.enabled),
            max_quality: read(object, "max_quality").unwrap_or(default.max_quality),
            id,
        })
    }
}

fn read<T: serde::de::DeserializeOwned>(object: &Map<String, Value>, key: &str) -> Option<T> {
    object.get(key).and_then(|value| serde_json::from_value(value.clone()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_are_conservative_and_open() {
        let prefs = Prefs::default();
        assert!(prefs.providers.is_empty());
        assert_eq!(prefs.audio.mode, SelectionMode::Order);
        assert_eq!(prefs.audio.max_quality, Quality::HiRes);
        assert!(!prefs.audio.data_saver);
        assert_eq!(prefs.audio.data_saver_max_quality, Quality::Normal);
        assert!(prefs.audio.normalize);
        assert!(prefs.audio.fallback);
    }

    #[test]
    fn round_trips_through_json() {
        let prefs = Prefs {
            providers: vec![
                ProviderConfig { id: "ytm".into(), kind: "ytmusic".into(), enabled: true, max_quality: Quality::High },
                ProviderConfig { id: "casa".into(), kind: "subsonic".into(), enabled: false, max_quality: Quality::HiRes },
            ],
            audio: AudioPrefs {
                order: vec!["casa".into(), "ytm".into()],
                mode: SelectionMode::BestQuality,
                max_quality: Quality::Lossless,
                data_saver: true,
                data_saver_max_quality: Quality::Low,
                normalize: false,
                fallback: false,
            },
        };
        let value = serde_json::to_value(&prefs).unwrap();
        assert_eq!(Prefs::from_value(&value), prefs);
        let strict: Prefs = serde_json::from_value(value).unwrap();
        assert_eq!(strict, prefs);
    }

    #[test]
    fn missing_fields_take_their_default() {
        let prefs = Prefs::from_value(&json!({ "audio": { "data_saver": true } }));
        assert!(prefs.audio.data_saver);
        assert!(prefs.audio.fallback);
        assert_eq!(prefs.audio.max_quality, Quality::HiRes);
        assert_eq!(Prefs::from_value(&json!({})), Prefs::default());
    }

    #[test]
    fn a_damaged_field_does_not_take_the_rest_with_it() {
        let prefs = Prefs::from_value(&json!({
            "audio": {
                "max_quality": "ultra",
                "mode": 7,
                "data_saver": "yes",
                "data_saver_max_quality": "low",
                "normalize": false,
                "fallback": null,
                "order": ["casa", 3, "Bad Id", "ytm", "casa", null]
            }
        }));
        let defaults = AudioPrefs::default();
        assert_eq!(prefs.audio.max_quality, defaults.max_quality);
        assert_eq!(prefs.audio.mode, defaults.mode);
        assert_eq!(prefs.audio.data_saver, defaults.data_saver);
        assert_eq!(prefs.audio.fallback, defaults.fallback);
        // What was fine is kept.
        assert_eq!(prefs.audio.data_saver_max_quality, Quality::Low);
        assert!(!prefs.audio.normalize);
        assert_eq!(prefs.audio.order, ["casa", "ytm"]);
    }

    #[test]
    fn a_damaged_section_falls_back_alone() {
        let providers_ok = json!({
            "providers": [{ "id": "ytm", "kind": "ytmusic", "enabled": false }],
            "audio": "garbage"
        });
        let prefs = Prefs::from_value(&providers_ok);
        assert_eq!(prefs.audio, AudioPrefs::default());
        assert_eq!(prefs.providers.len(), 1);
        assert!(!prefs.providers[0].enabled);

        let audio_ok = json!({
            "providers": "garbage",
            "audio": { "data_saver": true }
        });
        let prefs = Prefs::from_value(&audio_ok);
        assert!(prefs.providers.is_empty());
        assert!(prefs.audio.data_saver);

        for junk in [json!(null), json!(42), json!("x"), json!([1, 2])] {
            assert_eq!(Prefs::from_value(&junk), Prefs::default());
        }
    }

    #[test]
    fn damaged_provider_rows_are_skipped_one_by_one() {
        let prefs = Prefs::from_value(&json!({
            "providers": [
                { "id": "ytm", "kind": "ytmusic", "max_quality": "high" },
                "not an object",
                { "kind": "subsonic" },
                { "id": "Mi Servidor" },
                { "id": 12 },
                { "id": "ytm", "kind": "duplicate" },
                { "id": "casa", "enabled": "maybe", "max_quality": "ultra" }
            ]
        }));
        let ids: Vec<&str> = prefs.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["ytm", "casa"]);
        assert_eq!(prefs.providers[0].kind, "ytmusic");
        assert_eq!(prefs.providers[0].max_quality, Quality::High);
        // Damaged values inside a good row take their default; a missing kind is the id.
        assert!(prefs.providers[1].enabled);
        assert_eq!(prefs.providers[1].max_quality, Quality::HiRes);
        assert_eq!(prefs.providers[1].kind, "casa");
    }

    #[test]
    fn config_lookup_is_by_id() {
        let prefs = Prefs::from_value(&json!({ "providers": [{ "id": "ytm" }] }));
        assert!(prefs.config("ytm").is_some());
        assert!(prefs.config("casa").is_none());
    }

    #[test]
    fn serialized_prefs_hold_no_secret_fields() {
        let text = serde_json::to_string(&Prefs::default()).unwrap();
        for word in ["password", "token", "secret", "cookie"] {
            assert!(!text.contains(word));
        }
    }
}
