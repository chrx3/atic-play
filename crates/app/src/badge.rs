//! The quality badge of the player: "FLAC 24/96", "AAC 256", and the tooltip that says where the
//! sound comes from.
//!
//! What the engine reports it is playing wins over what the provider announced up front; the
//! announcement is the fallback while the engine has not read the file yet. Nothing is shown
//! when neither knows.

use gpui::{
    AnyElement, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use gpui_m3::{Chip, ChipSize, Tone, Tooltip};
use play_audio::PlayedFormat;
use play_provider::{Codec, MatchKind, StreamFormat};

use crate::model::NowSource;

/// What the badge says, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityBadge {
    /// "FLAC 24/96".
    pub text: String,
    /// Whether every bit of the source is kept: those get the accent colour.
    pub lossless: bool,
    /// "Sonando desde Casa · FLAC 24/96 · Salida 96 kHz".
    pub tooltip: String,
}

/// The badge for the song that is playing, from who gave the stream and what the engine says it
/// plays. `None` when the source is unknown or says nothing about the format.
pub fn quality_badge(now: Option<&NowSource>, played: Option<&PlayedFormat>) -> Option<QualityBadge> {
    let now = now?;
    let (text, lossless) = match played {
        Some(played) => (played_text(played, now.format.as_ref()), played.is_lossless()),
        None => {
            let format = now.format.as_ref()?;
            (format.badge(), format.lossless())
        }
    };
    let mut parts = vec![format!("Sonando desde {}", now.provider_name), text.clone()];
    if let Some(played) = played {
        parts.push(output_text(played));
    }
    match now.matched {
        MatchKind::Native => {}
        MatchKind::Isrc => parts.push("Emparejada por ISRC".to_string()),
        MatchKind::Metadata => parts.push("Emparejada por datos".to_string()),
    }
    Some(QualityBadge { text, lossless, tooltip: parts.join(" · ") })
}

/// The text for what the engine plays: the file's own depth and rate, and the bitrate the
/// provider announced when it is the same codec (the engine does not know it).
fn played_text(played: &PlayedFormat, announced: Option<&StreamFormat>) -> String {
    let codec = match played.codec.as_str() {
        "FLAC" => Codec::Flac,
        "ALAC" => Codec::Alac,
        "AAC" => Codec::Aac,
        "MP3" => Codec::Mp3,
        "Vorbis" => Codec::Vorbis,
        // Raw PCM is a WAV or an AIFF: the provider knows which.
        "PCM" => announced
            .map(|format| format.codec.clone())
            .filter(Codec::lossless)
            .unwrap_or_else(|| Codec::Other("PCM".to_string())),
        other => Codec::Other(other.to_string()),
    };
    let bitrate_kbps = announced
        .filter(|format| format.codec == codec)
        .and_then(|format| format.bitrate_kbps);
    StreamFormat {
        codec,
        bitrate_kbps,
        sample_rate: Some(played.sample_rate),
        bit_depth: played.bits_per_sample.and_then(|bits| u8::try_from(bits).ok()),
    }
    .badge()
}

/// "Salida 96 kHz", with a note when the engine converted the rate to fit the device.
fn output_text(played: &PlayedFormat) -> String {
    if played.resampled {
        format!(
            "Salida {} kHz (remuestreada desde {} kHz)",
            khz_text(played.output_rate),
            khz_text(played.sample_rate)
        )
    } else {
        format!("Salida {} kHz", khz_text(played.output_rate))
    }
}

/// 44100 -> "44,1", 96000 -> "96": the decimal comma of the reader.
fn khz_text(rate: u32) -> String {
    let text = format!("{:.1}", f64::from(rate) / 1000.);
    text.strip_suffix(".0").map_or_else(|| text.replace('.', ","), str::to_string)
}

/// The badge as a small tonal chip with its tooltip. Lossless gets the accent container; lossy
/// stays outlined and quiet, so the difference reads at a glance in light and dark.
pub fn chip(id: &'static str, badge: &QualityBadge) -> AnyElement {
    let chip = Chip::new(id, badge.text.clone()).size(ChipSize::Small).inert(true).max_w(px(120.));
    let chip = if badge.lossless { chip.tone(Tone::Tertiary) } else { chip.muted(true) };
    div()
        .id((id, 1usize))
        .flex_none()
        .tooltip(Tooltip::text(badge.tooltip.clone()))
        .child(chip)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now(format: Option<StreamFormat>, matched: MatchKind) -> NowSource {
        NowSource {
            provider_id: "casa".into(),
            provider_name: "Casa".into(),
            native_id: "s1".into(),
            format,
            matched,
        }
    }

    fn played(codec: &str, rate: u32, bits: Option<u32>, output: u32) -> PlayedFormat {
        PlayedFormat {
            codec: codec.into(),
            sample_rate: rate,
            bits_per_sample: bits,
            channels: 2,
            output_rate: output,
            resampled: rate != output,
        }
    }

    #[test]
    fn nothing_is_shown_without_a_source_or_a_format() {
        assert_eq!(quality_badge(None, None), None);
        assert_eq!(quality_badge(None, Some(&played("FLAC", 96_000, Some(24), 96_000))), None);
        assert_eq!(quality_badge(Some(&now(None, MatchKind::Native)), None), None);
    }

    #[test]
    fn the_announced_format_is_the_fallback_before_the_engine_reads_the_file() {
        let announced = StreamFormat::lossy(Codec::Aac, 256);
        let badge = quality_badge(Some(&now(Some(announced), MatchKind::Native)), None).unwrap();
        assert_eq!(badge.text, "AAC 256");
        assert!(!badge.lossless);
        assert_eq!(badge.tooltip, "Sonando desde Casa · AAC 256");
    }

    #[test]
    fn what_the_engine_plays_wins_over_the_announcement() {
        let announced = StreamFormat::lossless_pcm(Codec::Flac, 16, 44_100);
        let engine = played("FLAC", 96_000, Some(24), 96_000);
        let badge = quality_badge(Some(&now(Some(announced), MatchKind::Native)), Some(&engine)).unwrap();
        assert_eq!(badge.text, "FLAC 24/96");
        assert!(badge.lossless);
        assert_eq!(badge.tooltip, "Sonando desde Casa · FLAC 24/96 · Salida 96 kHz");
    }

    #[test]
    fn a_lossy_song_keeps_the_announced_bitrate_the_engine_does_not_know() {
        let announced = StreamFormat::lossy(Codec::Mp3, 320);
        let engine = played("MP3", 44_100, None, 44_100);
        let badge = quality_badge(Some(&now(Some(announced.clone()), MatchKind::Native)), Some(&engine)).unwrap();
        assert_eq!(badge.text, "MP3 320");
        assert!(!badge.lossless);
        // A different codec than announced does not borrow its bitrate.
        let other = played("AAC", 44_100, None, 44_100);
        let badge = quality_badge(Some(&now(Some(announced), MatchKind::Native)), Some(&other)).unwrap();
        assert_eq!(badge.text, "AAC");
    }

    #[test]
    fn a_resampled_output_says_so_in_the_tooltip() {
        let engine = played("FLAC", 96_000, Some(24), 48_000);
        let badge = quality_badge(Some(&now(None, MatchKind::Native)), Some(&engine)).unwrap();
        assert_eq!(badge.text, "FLAC 24/96");
        assert!(badge.tooltip.ends_with("Salida 48 kHz (remuestreada desde 96 kHz)"), "{}", badge.tooltip);
        let cd = played("FLAC", 44_100, Some(16), 44_100);
        let badge = quality_badge(Some(&now(None, MatchKind::Native)), Some(&cd)).unwrap();
        assert!(badge.tooltip.ends_with("Salida 44,1 kHz"), "{}", badge.tooltip);
    }

    #[test]
    fn a_song_found_in_another_source_says_how() {
        let announced = StreamFormat::lossy(Codec::Aac, 256);
        let by_isrc = quality_badge(Some(&now(Some(announced.clone()), MatchKind::Isrc)), None).unwrap();
        assert!(by_isrc.tooltip.ends_with("Emparejada por ISRC"));
        let by_data = quality_badge(Some(&now(Some(announced), MatchKind::Metadata)), None).unwrap();
        assert!(by_data.tooltip.ends_with("Emparejada por datos"));
    }

    #[test]
    fn raw_pcm_takes_its_name_from_the_provider() {
        let engine = played("PCM", 44_100, Some(16), 44_100);
        let wav = StreamFormat::lossless_pcm(Codec::Wav, 16, 44_100);
        let badge = quality_badge(Some(&now(Some(wav), MatchKind::Native)), Some(&engine)).unwrap();
        assert_eq!(badge.text, "WAV 16/44.1");
        assert!(badge.lossless);
        let unknown = quality_badge(Some(&now(None, MatchKind::Native)), Some(&engine)).unwrap();
        assert_eq!(unknown.text, "PCM");
        assert!(unknown.lossless, "the engine knows PCM is lossless even when the name is generic");
    }
}
