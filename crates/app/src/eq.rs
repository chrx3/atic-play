//! The equalizer presets in Spanish: names for the dialog and detection of "Personalizado".
//!
//! The curves themselves live in `play_audio::EqSettings::preset`; here only the words and the
//! comparison (with a small tolerance for the sliders) live, so the dialog stays honest without
//! touching the audio engine.

use play_audio::{EqPreset, EqSettings};

/// (preset, Spanish name) in dialog order.
pub const PRESETS: [(EqPreset, &str); 8] = [
    (EqPreset::Flat, "Plano"),
    (EqPreset::Bass, "Graves"),
    (EqPreset::Treble, "Agudos"),
    (EqPreset::Vocal, "Voz"),
    (EqPreset::Rock, "Rock"),
    (EqPreset::Electronic, "Electrónica"),
    (EqPreset::Classical, "Clásica"),
    (EqPreset::Acoustic, "Acústica"),
];

/// Spanish name of a preset.
pub fn preset_name(preset: EqPreset) -> &'static str {
    PRESETS
        .iter()
        .find_map(|(candidate, name)| (*candidate == preset).then_some(*name))
        .unwrap_or("Plano")
}

/// Which preset `bands` sound like, if any (within 0.15 dB per band). The preamp and the
/// headroom switch do not matter: "Personalizado" is about the curve.
pub fn detect_preset(bands: &[f32; 10]) -> Option<EqPreset> {
    PRESETS.iter().find_map(|(preset, _)| {
        let wanted = EqSettings::preset(*preset).bands;
        let close = wanted
            .iter()
            .zip(bands.iter())
            .all(|(wanted, got)| (wanted - got).abs() < 0.15);
        close.then_some(*preset)
    })
}

/// "+3,5 dB", "−2 dB": the decimal comma of the reader, without trailing zeros.
pub fn db_label(db: f32) -> String {
    let sign = if db > 0.05 { "+" } else { "" };
    let mut text = format!("{db:.1}");
    if text.starts_with('+') {
        text.remove(0);
    }
    if text.ends_with(".0") {
        text.truncate(text.len() - 2);
    }
    text = text.replace('.', ",").replace('-', "−");
    format!("{sign}{text} dB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_have_spanish_names_and_round_trip() {
        assert_eq!(preset_name(EqPreset::Bass), "Graves");
        assert_eq!(preset_name(EqPreset::Classical), "Clásica");
        for (preset, _) in PRESETS {
            let bands = EqSettings::preset(preset).bands;
            assert_eq!(detect_preset(&bands), Some(preset), "{preset:?}");
        }
    }

    #[test]
    fn a_touched_band_is_custom() {
        let mut bands = EqSettings::preset(EqPreset::Flat).bands;
        assert_eq!(detect_preset(&bands), Some(EqPreset::Flat));
        bands[3] = 1.0;
        assert_eq!(detect_preset(&bands), None);
        assert_eq!(db_label(3.5), "+3,5 dB");
        assert_eq!(db_label(-2.0), "−2 dB");
        assert_eq!(db_label(0.0), "0 dB");
    }
}
