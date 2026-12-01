//! How good the sound is, and how to ask for it.

use serde::{Deserialize, Serialize};

/// Audio quality tiers, from the smallest stream to the best one. The order is meaningful:
/// `Quality::High > Quality::Normal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Low,
    Normal,
    High,
    Lossless,
    HiRes,
}

impl Quality {
    pub const ALL: [Quality; 5] = [
        Quality::Low,
        Quality::Normal,
        Quality::High,
        Quality::Lossless,
        Quality::HiRes,
    ];

    /// Name for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Quality::Low => "Baja",
            Quality::Normal => "Normal",
            Quality::High => "Alta",
            Quality::Lossless => "Sin pérdida",
            Quality::HiRes => "Alta resolución",
        }
    }
}

/// What the player asks a provider for: the best quality it may return, never more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRequest {
    pub max: Quality,
}

impl StreamRequest {
    pub fn new(max: Quality) -> Self {
        Self { max }
    }
}

impl Default for StreamRequest {
    /// No cap.
    fn default() -> Self {
        Self::new(Quality::HiRes)
    }
}

/// Audio codec of a stream.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    Aac,
    Mp3,
    Flac,
    Alac,
    Vorbis,
    Opus,
    Wav,
    Aiff,
    Other(String),
}

impl Codec {
    pub fn lossless(&self) -> bool {
        matches!(self, Codec::Flac | Codec::Alac | Codec::Wav | Codec::Aiff)
    }

    /// Short name for badges.
    pub fn name(&self) -> String {
        match self {
            Codec::Aac => "AAC".into(),
            Codec::Mp3 => "MP3".into(),
            Codec::Flac => "FLAC".into(),
            Codec::Alac => "ALAC".into(),
            Codec::Vorbis => "Vorbis".into(),
            Codec::Opus => "Opus".into(),
            Codec::Wav => "WAV".into(),
            Codec::Aiff => "AIFF".into(),
            Codec::Other(name) => name.to_uppercase(),
        }
    }
}

/// What a stream actually is, as far as the provider knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    pub codec: Codec,
    /// Nominal bitrate, for lossy streams.
    pub bitrate_kbps: Option<u32>,
    /// In Hz.
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
}

impl StreamFormat {
    pub fn lossy(codec: Codec, bitrate_kbps: u32) -> Self {
        Self { codec, bitrate_kbps: Some(bitrate_kbps), sample_rate: None, bit_depth: None }
    }

    pub fn lossless_pcm(codec: Codec, bit_depth: u8, sample_rate: u32) -> Self {
        Self {
            codec,
            bitrate_kbps: None,
            sample_rate: Some(sample_rate),
            bit_depth: Some(bit_depth),
        }
    }

    pub fn lossless(&self) -> bool {
        self.codec.lossless()
    }

    /// Short label for the player: "FLAC 24/96", "FLAC 16/44.1", "AAC 256". Parts that the
    /// provider did not report are left out rather than guessed.
    pub fn badge(&self) -> String {
        let name = self.codec.name();
        if self.lossless() {
            match (self.bit_depth, self.sample_rate) {
                (Some(depth), Some(rate)) => format!("{name} {depth}/{}", khz(rate)),
                _ => name,
            }
        } else {
            match self.bitrate_kbps {
                Some(bitrate) => format!("{name} {bitrate}"),
                None => name,
            }
        }
    }

    /// The tier this format falls in, for comparing what different providers really deliver.
    pub fn quality(&self) -> Quality {
        if self.lossless() {
            let hi_res = self.bit_depth.is_some_and(|depth| depth > 16)
                || self.sample_rate.is_some_and(|rate| rate > 48_000);
            return if hi_res { Quality::HiRes } else { Quality::Lossless };
        }
        match self.bitrate_kbps {
            None => Quality::Normal,
            Some(bitrate) if bitrate < 96 => Quality::Low,
            Some(bitrate) if bitrate < 192 => Quality::Normal,
            Some(_) => Quality::High,
        }
    }
}

/// 44100 -> "44.1", 96000 -> "96".
fn khz(rate: u32) -> String {
    let text = format!("{:.1}", f64::from(rate) / 1000.);
    text.strip_suffix(".0").map_or(text.clone(), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualities_are_ordered_from_smallest_to_best() {
        assert!(Quality::Low < Quality::Normal);
        assert!(Quality::Normal < Quality::High);
        assert!(Quality::High < Quality::Lossless);
        assert!(Quality::Lossless < Quality::HiRes);
        assert_eq!(Quality::High.min(Quality::Low), Quality::Low);
        let mut shuffled = vec![Quality::HiRes, Quality::Low, Quality::Lossless, Quality::Normal];
        shuffled.sort();
        assert_eq!(shuffled, [Quality::Low, Quality::Normal, Quality::Lossless, Quality::HiRes]);
    }

    #[test]
    fn badge_for_hi_res_and_cd_quality() {
        let hi_res = StreamFormat::lossless_pcm(Codec::Flac, 24, 96_000);
        assert_eq!(hi_res.badge(), "FLAC 24/96");
        let cd = StreamFormat::lossless_pcm(Codec::Flac, 16, 44_100);
        assert_eq!(cd.badge(), "FLAC 16/44.1");
        assert_eq!(StreamFormat::lossless_pcm(Codec::Flac, 24, 88_200).badge(), "FLAC 24/88.2");
        assert_eq!(StreamFormat::lossless_pcm(Codec::Alac, 24, 192_000).badge(), "ALAC 24/192");
        assert_eq!(StreamFormat::lossless_pcm(Codec::Flac, 16, 48_000).badge(), "FLAC 16/48");
    }

    #[test]
    fn badge_for_lossy_streams() {
        assert_eq!(StreamFormat::lossy(Codec::Aac, 256).badge(), "AAC 256");
        assert_eq!(StreamFormat::lossy(Codec::Mp3, 320).badge(), "MP3 320");
        assert_eq!(StreamFormat::lossy(Codec::Opus, 160).badge(), "Opus 160");
        assert_eq!(StreamFormat::lossy(Codec::Other("wma".into()), 128).badge(), "WMA 128");
    }

    #[test]
    fn badge_leaves_out_what_is_unknown() {
        let unknown_lossy = StreamFormat { codec: Codec::Aac, bitrate_kbps: None, sample_rate: None, bit_depth: None };
        assert_eq!(unknown_lossy.badge(), "AAC");
        let only_rate = StreamFormat {
            codec: Codec::Flac,
            bitrate_kbps: Some(900),
            sample_rate: Some(44_100),
            bit_depth: None,
        };
        assert_eq!(only_rate.badge(), "FLAC");
    }

    #[test]
    fn lossless_follows_the_codec() {
        assert!(Codec::Flac.lossless());
        assert!(Codec::Alac.lossless());
        assert!(Codec::Wav.lossless());
        assert!(Codec::Aiff.lossless());
        assert!(!Codec::Aac.lossless());
        assert!(!Codec::Other("flac-ish".into()).lossless());
        assert!(StreamFormat::lossless_pcm(Codec::Alac, 16, 44_100).lossless());
        assert!(!StreamFormat::lossy(Codec::Mp3, 320).lossless());
    }

    #[test]
    fn format_maps_back_to_a_tier() {
        assert_eq!(StreamFormat::lossless_pcm(Codec::Flac, 24, 96_000).quality(), Quality::HiRes);
        assert_eq!(StreamFormat::lossless_pcm(Codec::Flac, 24, 48_000).quality(), Quality::HiRes);
        assert_eq!(StreamFormat::lossless_pcm(Codec::Flac, 16, 44_100).quality(), Quality::Lossless);
        assert_eq!(StreamFormat::lossy(Codec::Aac, 256).quality(), Quality::High);
        assert_eq!(StreamFormat::lossy(Codec::Aac, 128).quality(), Quality::Normal);
        assert_eq!(StreamFormat::lossy(Codec::Opus, 64).quality(), Quality::Low);
    }

    #[test]
    fn quality_serializes_in_snake_case() {
        assert_eq!(serde_json::to_string(&Quality::HiRes).unwrap(), "\"hi_res\"");
        assert_eq!(serde_json::from_str::<Quality>("\"lossless\"").unwrap(), Quality::Lossless);
        assert!(serde_json::from_str::<Quality>("\"ultra\"").is_err());
    }

    #[test]
    fn labels_are_spanish() {
        assert_eq!(Quality::Lossless.label(), "Sin pérdida");
        assert_eq!(Quality::ALL.len(), 5);
    }
}
